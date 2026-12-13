//! `/model`'s install screens (model-install MIA6a: design section 6.2 as
//! the revision for main has it).
//!
//! Enter on an Available row, or `/model install ID`, opens "Install
//! model": the model's name and ID, the repository and commit its files
//! come from, what is left to download and what is already here, the free
//! disk space after the install, the license when the catalog names one and,
//! on Linux, the one quantization Quip offers. Install asks the Quip service
//! for a job, which downloads the model from Hugging Face only and verifies
//! it. The screen then follows the job, "Downloading model" and "Verifying
//! model", with its message, a 40-cell bar and the bytes, rate and ETA.
//! Esc asks "Stop download?": Yes stops the job and keeps its files, No
//! goes back, and Keep in background closes the screen while the job runs
//! on, its progress in the footer; Ctrl+C keeps it in the background at
//! once, so a second one quits Quip and leaves the job to the service. The
//! job belongs to the service, so quitting the terminal leaves it running,
//! and `/model` shows it again: its row says how far it is, and Enter opens
//! its progress.
//!
//! The result offers what applies. "Use for all agents" opens `/settings`
//! on the Model row with the model selected. On a Mac its save makes the
//! model every agent's default from the next turn, as the managed engine
//! serves every installed model without a restart (MIA4); on Linux the
//! save restarts the service to load it. Without a managed engine the setup
//! command is copied instead. "Measure
//! capacity" is offered for the model the settings run only, as a probe
//! measures that one. When Hugging Face failed in a way the download in a
//! terminal may get around through the Pirate Face mirror, which the
//! service never uses, "Try again" asks the service again and "Copy
//! download command" copies `quip model download ID` to run in another
//! terminal; running that download inside this terminal waits for MIA6b.
//! A job that ends with no screen showing it, as one kept in the
//! background, leaves a notice with how it ended and what to do next, and
//! `/model` shows a failed one on its row, where Enter opens its result. A
//! service from before model jobs keeps `/model`'s earlier Enter, which
//! copies the download command, and says the service is older.
//!
//! A job paused with `quip model pause` (MIA2b) keeps its progress screen,
//! titled "Install paused", with Resume, which puts it back in the queue,
//! and Done; Esc still asks whether to stop it. The footer and its `/model`
//! row say `paused 19%`.

use super::{CatalogRow, ModelSwitch, wrap};
use crate::keymap::{Action::*, Keymap};
use crate::{
    app::{
        App,
        selection::CopySource,
        settings::{hint, push_choices, push_text},
    },
    network::{Action, ModelJobs, ModelJobsUpdate, older_service_note},
    settings::CatalogModelState,
    transcript::safe_text,
};
use crossterm::event::KeyEvent;
#[cfg(test)]
use crossterm::event::{KeyCode, KeyModifiers};
use quip_types::{
    CommandId, ModelFailureKind, ModelInstallRequest, ModelJob, ModelJobPhase,
    models::{human_bytes, human_duration},
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use tokio::sync::mpsc;

#[cfg(test)]
use super::tests::role;
#[cfg(not(test))]
use crate::palette::role;

#[cfg(test)]
pub(in crate::app) mod tests;

/// The progress bar's cells, as the reference UI's download bar has.
const BAR_CELLS: usize = 40;
/// The width of the confirmation's labels, `Quantization` and a gap.
const LABEL_WIDTH: usize = 14;

/// Whether the service takes model installs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Support {
    /// Not known yet: Enter offers the install, and an older service's
    /// refusal falls back.
    #[default]
    Unknown,
    Yes,
    /// The service cannot read model requests.
    Older,
}

/// What the app knows of the service's model jobs, the screen that shows
/// one, and what it asks the worker for.
#[derive(Default)]
pub(in crate::app) struct Installs {
    /// Every job the service keeps, newest first, as last read.
    jobs: Vec<ModelJob>,
    support: Support,
    pub(in crate::app) screen: Option<Screen>,
    /// Actions for the worker, sent after a key or an update.
    outbox: Vec<Action>,
    /// What a screen waiting for the service says while it is away.
    away: Option<String>,
    /// The jobs were asked for once a chat was open.
    asked: bool,
    /// The worker reads a running job fast: a progress screen shows.
    fast: bool,
    /// `/model install ID` waits for the host's read of the catalog.
    pub(super) pending_open: Option<String>,
    /// Installs a screen kept in the background before the service
    /// answered them: their models' IDs, oldest first.
    waiting: Vec<String>,
}

/// What `/model`'s list shows of the jobs.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct PanelView {
    /// The service may take installs: it has not said it cannot.
    pub(super) installs: bool,
    /// The jobs that still run, newest first.
    pub(super) jobs: Vec<ModelJob>,
    /// Each model's newest job when it failed, newest first.
    pub(super) failed: Vec<ModelJob>,
}

impl PanelView {
    /// The newest job that still runs for `model`.
    pub(super) fn job(&self, model: &str) -> Option<&ModelJob> {
        self.jobs.iter().find(|job| job.model == model)
    }

    /// `model`'s newest job, when it failed.
    pub(super) fn failed(&self, model: &str) -> Option<&ModelJob> {
        self.failed.iter().find(|job| job.model == model)
    }
}

/// An install screen over `/model`.
pub(in crate::app) struct Screen {
    row: CatalogRow,
    view: View,
    selected: usize,
    /// The job the screen follows, as last read.
    job: Option<ModelJob>,
    /// The install sent and not answered yet.
    request: Option<ModelInstallRequest>,
    /// Yes was chosen: the job is stopping.
    stopping: bool,
    /// Resume was chosen for the paused job, and the service has not
    /// answered.
    resuming: bool,
    /// The service answered Resume with the job still paused, as when
    /// another terminal paused it again at once.
    still_paused: bool,
    /// Why an install or a stop did not go through.
    note: Option<String>,
    /// The note says the service is away, so its next answer clears it.
    note_clears: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Confirm,
    Progress,
    Stop,
    Result,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    Install,
    Back,
    Yes,
    No,
    Background,
    UseForAll,
    CopySetup,
    Measure,
    TryAgain,
    CopyDownload,
    Resume,
    Done,
}

/// What a key on the screen asks the app to do.
#[derive(Debug, PartialEq, Eq)]
enum Effect {
    Stay,
    /// The screen closed; `/model` shows again when it is open.
    Close,
    /// The screen closed, and the status says what became of the install.
    Closed(String),
    /// Keep in background, or Ctrl+C: the screen closed while the job
    /// runs.
    Hide,
    /// Open `/settings` on the Model row with this model.
    UseForAll(String),
    /// Open the hardware probe's plan.
    Measure,
    /// Copy `command` and leave `notice` in the transcript.
    Copy {
        command: String,
        notice: String,
    },
}

/// What an update asks the app to say.
enum Said {
    /// The service is older: Enter's earlier behaviour for the row, with the
    /// state that says so.
    Older(Box<CatalogRow>, String),
    Status(String),
    /// How something the user started ended with no screen to show it: a
    /// notice.
    Notice(String),
}

/// Whether a job in `phase` still runs: not finished, and not in a phase a
/// later service added, which this client cannot follow.
fn running(phase: ModelJobPhase) -> bool {
    !phase.is_finished() && phase != ModelJobPhase::Unknown
}

impl Installs {
    /// The service may take installs.
    pub(super) fn supported(&self) -> bool {
        self.support != Support::Older
    }

    /// Send `action` to the worker with the next requests.
    pub(super) fn queue(&mut self, action: Action) {
        self.outbox.push(action);
    }

    pub(super) fn panel_view(&self) -> PanelView {
        // The jobs are newest first, so a model's first is its newest.
        let mut seen = std::collections::HashSet::new();
        let failed = self
            .jobs
            .iter()
            .filter(|job| seen.insert(job.model.as_str()))
            .filter(|job| {
                matches!(
                    job.phase,
                    ModelJobPhase::Failed | ModelJobPhase::NeedsTerminal
                )
            })
            .cloned()
            .collect();
        PanelView {
            installs: self.supported(),
            jobs: self
                .jobs
                .iter()
                .filter(|job| running(job.phase))
                .cloned()
                .collect(),
            failed,
        }
    }

    /// `models: qwen4-standard 23% · 9m` for the footer while a job runs:
    /// the newest one that downloads or verifies, else the newest waiting,
    /// else the newest paused. While the service is away the rate and ETA
    /// are stale, so it says so instead; an install kept in the background
    /// before the service answered waits for it.
    pub(in crate::app) fn footer(&self) -> Option<String> {
        let job = self
            .jobs
            .iter()
            .find(|job| {
                matches!(
                    job.phase,
                    ModelJobPhase::Checking | ModelJobPhase::Downloading | ModelJobPhase::Verifying
                )
            })
            .or_else(|| {
                self.jobs
                    .iter()
                    .find(|job| running(job.phase) && job.phase != ModelJobPhase::Paused)
            })
            .or_else(|| self.jobs.iter().find(|job| running(job.phase)));
        let Some(job) = job else {
            let model = self.waiting.first()?;
            return Some(format!("models: {model} waits for the service"));
        };
        let away = self.away.is_some();
        let mut state = match job.phase {
            ModelJobPhase::Downloading => match job.progress.eta_seconds {
                Some(eta) if !away => format!("{}% · {}", percent(job), short_duration(eta)),
                _ => format!("{}%", percent(job)),
            },
            ModelJobPhase::Verifying => format!("verifying {}%", percent(job)),
            ModelJobPhase::Checking => "checking".into(),
            ModelJobPhase::Paused => format!("paused {}%", percent(job)),
            _ => "queued".into(),
        };
        if away {
            state.push_str(" · service away");
        }
        Some(format!("models: {} {state}", job.model))
    }

    /// Whether a progress screen shows, which the worker reads fast for.
    fn watching(&self) -> bool {
        self.screen
            .as_ref()
            .is_some_and(|screen| matches!(screen.view, View::Progress | View::Stop))
    }

    /// Open the screen on `row`: its job's progress when one runs, else,
    /// with `failed`, the result of its newest job when that failed, else
    /// the confirmation.
    fn open(&mut self, row: CatalogRow, failed: bool) {
        let running_job = row.job.clone().or_else(|| {
            self.jobs
                .iter()
                .find(|job| job.model == row.id && running(job.phase))
                .cloned()
        });
        let (view, job) = match running_job {
            Some(job) => (View::Progress, Some(job)),
            None => match row.failed.clone().filter(|_| failed) {
                Some(job) => (View::Result, Some(job)),
                None => (View::Confirm, None),
            },
        };
        self.screen = Some(Screen {
            row,
            view,
            selected: 0,
            job,
            request: None,
            stopping: false,
            resuming: false,
            still_paused: false,
            note: None,
            note_clears: false,
        });
    }

    fn update(&mut self, update: ModelJobsUpdate) -> Option<Said> {
        match update {
            ModelJobsUpdate::Jobs(jobs) => {
                self.support = Support::Yes;
                self.jobs = jobs;
                self.answered();
                self.follow()
            }
            ModelJobsUpdate::Job(job) => {
                self.support = Support::Yes;
                self.answered();
                self.waiting.retain(|model| *model != job.model);
                match self.jobs.iter_mut().find(|known| known.id == job.id) {
                    Some(known) => *known = (*job).clone(),
                    None => self.jobs.insert(0, (*job).clone()),
                }
                if let Some(screen) = &mut self.screen
                    && (screen.job.as_ref().is_some_and(|known| known.id == job.id)
                        || (screen.request.is_some() && screen.row.id == job.model))
                {
                    screen.request = None;
                    // The answer to Resume, however the job stands: Resume
                    // can be chosen again while it is paused.
                    if std::mem::take(&mut screen.resuming) {
                        screen.still_paused = job.phase == ModelJobPhase::Paused;
                    }
                    screen.job = Some(*job);
                }
                self.follow()
            }
            ModelJobsUpdate::Older { state, requested } => {
                self.support = Support::Older;
                self.jobs.clear();
                if !requested {
                    return None;
                }
                if self
                    .screen
                    .as_ref()
                    .is_some_and(|screen| screen.request.is_some())
                {
                    let screen = self.screen.take()?;
                    self.waiting.clear();
                    return Some(Said::Older(Box::new(screen.row), state));
                }
                // An install kept in the background will not start.
                let waiting = std::mem::take(&mut self.waiting);
                (!waiting.is_empty()).then(|| {
                    Said::Notice(format!("{} did not install. {state}", waiting.join(", ")))
                })
            }
            ModelJobsUpdate::Away(state) => {
                if state.is_none()
                    && let Some(screen) = &mut self.screen
                    && std::mem::take(&mut screen.note_clears)
                {
                    screen.note = None;
                }
                self.away = state;
                None
            }
            ModelJobsUpdate::InstallFailed { model, reason } => {
                if let Some(screen) = &mut self.screen
                    && screen.request.is_some()
                    && screen.row.id == model
                {
                    screen.request = None;
                    screen.view = View::Result;
                    screen.selected = 0;
                    screen.note = Some(reason);
                    screen.note_clears = false;
                    return None;
                }
                // No screen asks for it any more: an install kept in the
                // background, or one whose screen closed meanwhile.
                self.waiting.retain(|waiting| *waiting != model);
                Some(Said::Notice(reason))
            }
            ModelJobsUpdate::CancelFailed { reason, away } => match &mut self.screen {
                Some(screen) => {
                    screen.stopping = false;
                    screen.note = Some(reason);
                    screen.note_clears = away;
                    None
                }
                None => Some(Said::Status(reason)),
            },
            ModelJobsUpdate::ResumeFailed { reason, away } => match &mut self.screen {
                Some(screen) if screen.resuming => {
                    screen.resuming = false;
                    screen.note = Some(reason);
                    screen.note_clears = away;
                    None
                }
                _ => Some(Said::Status(reason)),
            },
        }
    }

    /// The service answered: a note that said it was away goes.
    fn answered(&mut self) {
        if let Some(screen) = &mut self.screen
            && std::mem::take(&mut screen.note_clears)
        {
            screen.note = None;
        }
    }

    /// Follow the screen's job in the jobs just read, and show its result
    /// once it ends. A stop the user asked for closes the screen instead,
    /// with what is kept. A result that replaces the stop question starts
    /// on Done, so an Enter meant for the question does nothing it did
    /// not ask.
    fn follow(&mut self) -> Option<Said> {
        let screen = self.screen.as_mut()?;
        if let Some(job) = &screen.job
            && let Some(newer) = self.jobs.iter().find(|known| known.id == job.id)
        {
            screen.job = Some(newer.clone());
        }
        let job = screen.job.as_ref()?;
        if job.phase != ModelJobPhase::Paused {
            screen.resuming = false;
            screen.still_paused = false;
        }
        if running(job.phase) || !matches!(screen.view, View::Progress | View::Stop) {
            return None;
        }
        if screen.stopping && job.phase == ModelJobPhase::Cancelled {
            let said = job.message.clone();
            self.screen = None;
            return Some(Said::Status(said));
        }
        let asked = screen.view == View::Stop;
        screen.view = View::Result;
        screen.stopping = false;
        screen.note = None;
        screen.note_clears = false;
        screen.selected = if asked {
            screen.choices().len().saturating_sub(1)
        } else {
            0
        };
        None
    }
}

impl Screen {
    fn name(&self) -> &str {
        &self.row.name
    }

    /// Whether the screen's job is paused.
    fn paused(&self) -> bool {
        self.job
            .as_ref()
            .is_some_and(|job| job.phase == ModelJobPhase::Paused)
    }

    fn choices(&self) -> Vec<Choice> {
        match self.view {
            View::Confirm => vec![Choice::Install, Choice::Back],
            View::Progress if self.paused() && !self.stopping => {
                vec![Choice::Resume, Choice::Done]
            }
            View::Progress => Vec::new(),
            View::Stop => vec![Choice::Yes, Choice::No, Choice::Background],
            View::Result => {
                let mut choices = Vec::new();
                match self.job.as_ref() {
                    Some(job) if job.phase == ModelJobPhase::Installed => {
                        if !self.row.install.configured {
                            choices.push(match self.row.switch {
                                ModelSwitch::Setup => Choice::CopySetup,
                                _ => Choice::UseForAll,
                            });
                        }
                        if self.row.install.configured {
                            choices.push(Choice::Measure);
                        }
                    }
                    // Hugging Face may answer the service next time, as after
                    // a dropped connection; else the terminal's download may
                    // get around it.
                    Some(job) if job.phase == ModelJobPhase::NeedsTerminal => {
                        choices.push(Choice::TryAgain);
                        choices.push(Choice::CopyDownload);
                    }
                    Some(job)
                        if job.phase == ModelJobPhase::Cancelled
                            || (job.phase == ModelJobPhase::Failed
                                && job
                                    .failure
                                    .as_ref()
                                    .is_some_and(|failure| failure.resumable)) =>
                    {
                        choices.push(Choice::TryAgain);
                    }
                    _ => {}
                }
                choices.push(Choice::Done);
                choices
            }
        }
    }

    fn label(&self, choice: Choice) -> &'static str {
        match choice {
            Choice::Install => "Install",
            Choice::Back => "Back",
            Choice::Yes => "Yes",
            Choice::No => "No",
            Choice::Background => "Keep in background",
            Choice::UseForAll => "Use for all agents",
            Choice::CopySetup => "Copy setup command",
            Choice::Measure => "Measure capacity",
            Choice::TryAgain
                if self
                    .job
                    .as_ref()
                    .is_some_and(|job| job.phase == ModelJobPhase::Cancelled) =>
            {
                "Install again"
            }
            Choice::TryAgain => "Try again",
            Choice::CopyDownload => "Copy download command",
            Choice::Resume => "Resume",
            Choice::Done => "Done",
        }
    }

    /// Send the install, or send it again after a failure or a stop, with
    /// a new command ID.
    fn install(&mut self, outbox: &mut Vec<Action>) {
        let request = ModelInstallRequest {
            command_id: CommandId::new(),
            model: self.row.id.clone(),
        };
        outbox.push(Action::ModelJobs(ModelJobs::Install(request.clone())));
        self.request = Some(request);
        self.job = None;
        self.view = View::Progress;
        self.selected = 0;
        self.stopping = false;
        self.resuming = false;
        self.still_paused = false;
        self.note = None;
        self.note_clears = false;
    }

    fn key(&mut self, key: KeyEvent, outbox: &mut Vec<Action>, keys: &Keymap) -> Effect {
        let action = keys.selection_with_letters(&key);
        let interrupt = keys.matches(AppClear, &key);
        if action == Some(TuiSelectCancel) || interrupt {
            return match self.view {
                View::Confirm | View::Result => Effect::Close,
                // Ctrl+C keeps the job, so a second one quits Quip and
                // leaves it to the service.
                View::Progress | View::Stop if interrupt => Effect::Hide,
                View::Progress => {
                    self.view = View::Stop;
                    self.selected = 0;
                    Effect::Stay
                }
                View::Stop => {
                    self.view = View::Progress;
                    Effect::Stay
                }
            };
        }
        let choices = self.choices();
        if choices.is_empty() {
            return Effect::Stay;
        }
        let selected = self.selected.min(choices.len() - 1);
        match action {
            Some(TuiSelectUp) => self.selected = (selected + choices.len() - 1) % choices.len(),
            Some(TuiSelectDown) => self.selected = (selected + 1) % choices.len(),
            Some(TuiSelectPageUp) => self.selected = 0,
            Some(TuiSelectPageDown) => self.selected = choices.len() - 1,
            Some(TuiSelectConfirm) => return self.choose(choices[selected], outbox),
            _ => {}
        }
        Effect::Stay
    }

    fn choose(&mut self, choice: Choice, outbox: &mut Vec<Action>) -> Effect {
        let row = &self.row;
        match choice {
            Choice::Install | Choice::TryAgain => self.install(outbox),
            Choice::Back | Choice::Done => return Effect::Close,
            Choice::Yes => {
                if let Some(job) = &self.job {
                    outbox.push(Action::ModelJobs(ModelJobs::Cancel(job.id)));
                    self.stopping = true;
                    self.note = None;
                    self.view = View::Progress;
                } else {
                    // The service has not answered it: it is not sent
                    // again, and a job it started all the same is stopped.
                    if let Some(request) = self.request.take() {
                        outbox.push(Action::ModelJobs(ModelJobs::Forget(request.command_id)));
                    }
                    return Effect::Closed(format!(
                        "Stopped asking the Quip service to install {}.",
                        safe_text(&row.id)
                    ));
                }
            }
            Choice::No => self.view = View::Progress,
            Choice::Resume => {
                if let Some(job) = &self.job
                    && !self.resuming
                {
                    outbox.push(Action::ModelJobs(ModelJobs::Resume(job.id)));
                    self.resuming = true;
                    self.still_paused = false;
                    self.note = None;
                    self.note_clears = false;
                }
            }
            Choice::Background => return Effect::Hide,
            Choice::UseForAll => return Effect::UseForAll(row.id.clone()),
            Choice::Measure => return Effect::Measure,
            Choice::CopySetup => {
                return Effect::Copy {
                    command: row.setup.clone(),
                    notice: format!(
                        "Run `{}` in a terminal to set up Quip's managed engine with {}.",
                        row.setup, row.name
                    ),
                };
            }
            Choice::CopyDownload => {
                return Effect::Copy {
                    command: row.download.clone(),
                    notice: format!(
                        "Run `{}` in another terminal to download {} there. If Hugging Face \
                         fails again, it can continue from the Pirate Face mirror after a privacy \
                         notice, when that fallback is on; the Quip service never uses the \
                         mirror. The files already downloaded are kept.",
                        row.download, row.name
                    ),
                };
            }
        }
        Effect::Stay
    }

    /// The title, which names what the job does: it may wait in the
    /// queue, check its files, download or verify.
    fn title(&self) -> &'static str {
        let phase = self.job.as_ref().map(|job| job.phase);
        match self.view {
            View::Confirm => "Install model",
            View::Stop => match phase {
                Some(ModelJobPhase::Downloading) => "Stop download?",
                Some(ModelJobPhase::Verifying) => "Stop verifying?",
                _ => "Stop install?",
            },
            View::Progress => match phase {
                Some(ModelJobPhase::Downloading) => "Downloading model",
                Some(ModelJobPhase::Verifying) => "Verifying model",
                Some(ModelJobPhase::Paused) => "Install paused",
                _ => "Installing model",
            },
            View::Result => match phase {
                Some(ModelJobPhase::Installed) => "Model installed",
                Some(ModelJobPhase::Cancelled) => "Install stopped",
                Some(ModelJobPhase::Unknown) => "Installing model",
                _ => "Install failed",
            },
        }
    }

    /// What the stop question says Yes stops, by what the job does, and
    /// what the other choices do.
    fn stop_text(&self) -> String {
        let name = self.name();
        let yes = match self.job.as_ref().map(|job| job.phase) {
            None => {
                return format!(
                    "Yes stops asking the Quip service to install {name}; nothing has started \
                     yet. No goes back, and Keep in background closes this screen while the \
                     install waits for the service, which starts it when it answers."
                );
            }
            Some(ModelJobPhase::Queued) => format!("Yes takes {name} out of the queue."),
            Some(ModelJobPhase::Verifying) => format!("Yes stops verifying {name}."),
            Some(ModelJobPhase::Downloading) => format!("Yes stops downloading {name}."),
            Some(ModelJobPhase::Paused) => {
                return format!(
                    "Yes ends the paused install of {name}. The files downloaded so far are \
                     kept, and installing it again continues from them. No goes back, and Keep \
                     in background closes this screen; the install stays paused, as the footer \
                     shows."
                );
            }
            Some(_) => format!("Yes stops installing {name}."),
        };
        format!(
            "{yes} The files downloaded so far are kept, and installing it again continues from \
             them. No goes back, and Keep in background closes this screen while the Quip \
             service keeps installing it, with its progress in the footer."
        )
    }

    fn rows(
        &self,
        width: u16,
        height: u16,
        away: Option<&str>,
        keys: &Keymap,
    ) -> Vec<Line<'static>> {
        let accent = role("accent");
        let muted = role("muted");
        let mut rows = vec![Line::raw("")];
        push_words(
            &mut rows,
            self.title(),
            " ",
            width,
            accent.add_modifier(Modifier::BOLD),
        );
        rows.push(Line::raw(""));
        // What the screen leaves out first when the terminal is short.
        let mut optional = Vec::new();
        match self.view {
            View::Confirm => {
                self.confirm_rows(&mut rows, width);
                optional.push(Line::raw(""));
                push_words(
                    &mut optional,
                    "The Quip service downloads it from Hugging Face, verifies every file \
                     against its pinned SHA-256 and keeps going when this terminal closes.",
                    " ",
                    width,
                    muted,
                );
            }
            View::Progress => self.progress_rows(&mut rows, width, away),
            View::Stop => push_words(&mut rows, &self.stop_text(), " ", width, muted),
            View::Result => self.result_rows(&mut rows, width),
        }
        let height = usize::from(height);
        let choices = self.choices();
        // Each choice, a blank row between two, and one before them.
        let choice_rows = choices.len() * 2;
        // The hint and the blank row before it.
        let hint_rows = 2;
        if rows.len() + optional.len() + choice_rows + hint_rows <= height {
            rows.extend(optional);
        }
        if !choices.is_empty() {
            rows.push(Line::raw(""));
            let options: Vec<String> = choices
                .iter()
                .map(|choice| self.label(*choice).to_owned())
                .collect();
            let selected = self.selected.min(options.len() - 1);
            let available = height.saturating_sub(rows.len() + hint_rows).max(1);
            push_choices(
                &mut rows, &options, selected, width, available, accent, muted,
            );
        }
        rows.push(Line::raw(""));
        let cancel = keys.compact_cancel("esc");
        let label = match self.view {
            View::Progress => "stop",
            View::Stop => "back",
            View::Confirm | View::Result => "close",
        };
        rows.push(if choices.is_empty() {
            hint(&[(cancel, label)], muted)
        } else {
            hint(
                &[
                    (&keys.navigation(), "navigate"),
                    (keys.text(TuiSelectConfirm), "select"),
                    (cancel, label),
                ],
                muted,
            )
        });
        if rows.len() < height {
            rows.push(Line::raw(""));
        }
        rows
    }

    fn confirm_rows(&self, rows: &mut Vec<Line<'static>>, width: u16) {
        let row = &self.row;
        let facts = &row.install;
        let muted = role("muted");
        push_words(rows, &row.name, " ", width, role("text"));
        let mut fields = vec![
            ("ID", row.id.clone(), muted),
            ("Repository", facts.repository.clone(), muted),
            ("Commit", facts.revision.clone(), muted),
            ("Download", download_line(facts), muted),
        ];
        let place = facts
            .destination
            .as_ref()
            .map(|path| path.display().to_string());
        let remaining = facts
            .total_bytes
            .saturating_sub(facts.present_bytes.unwrap_or(0));
        let disk = match (&place, facts.free_bytes) {
            (Some(place), Some(free)) => {
                let needed = remaining.saturating_add(facts.margin_bytes);
                if remaining > 0 && free < needed {
                    (
                        format!(
                            "needs {} more free in {place}, with the {} the Quip service keeps \
                             free",
                            human_bytes(needed - free),
                            human_bytes(facts.margin_bytes)
                        ),
                        role("warning"),
                    )
                } else {
                    (
                        format!(
                            "{} after the install, in {place}",
                            human_bytes(free - remaining)
                        ),
                        muted,
                    )
                }
            }
            (Some(place), None) => (format!("could not be read for {place}"), muted),
            (None, _) => (
                "could not be read: the saved location is unknown".into(),
                muted,
            ),
        };
        fields.push(("Free disk", disk.0, disk.1));
        if let Some(license) = &facts.license {
            fields.push(("License", license.clone(), muted));
        }
        if let Some(quantization) = &facts.quantization {
            fields.push((
                "Quantization",
                format!("{quantization}, the one Quip offers on this platform"),
                muted,
            ));
        }
        for (label, value, style) in fields {
            push_field(rows, label, &value, width, style);
        }
    }

    fn progress_rows(&self, rows: &mut Vec<Line<'static>>, width: u16, away: Option<&str>) {
        let muted = role("muted");
        match &self.job {
            Some(job) => {
                push_words(rows, &job.message, " ", width, role("text"));
                rows.push(bar(job, usize::from(width)));
                push_words(rows, &job.progress_line(), " ", width, muted);
            }
            None => push_words(
                rows,
                &format!("Asking the Quip service to install {}.", self.name()),
                " ",
                width,
                role("text"),
            ),
        }
        if self.stopping {
            push_words(
                rows,
                "Stopping the install; the files downloaded so far are kept.",
                " ",
                width,
                muted,
            );
        } else if self.resuming {
            push_words(
                rows,
                "Asking the Quip service to resume the install.",
                " ",
                width,
                muted,
            );
        } else if self.paused() {
            push_words(
                rows,
                "Resume puts the install back in the queue, to continue from the files already \
                 downloaded; Done leaves it paused.",
                " ",
                width,
                muted,
            );
            if self.still_paused {
                push_words(
                    rows,
                    "The install is still paused; Resume tries again.",
                    " ",
                    width,
                    role("warning"),
                );
            }
        }
        if let Some(away) = away {
            push_words(rows, away, " ", width, role("warning"));
        }
        if let Some(note) = &self.note {
            push_words(rows, note, " ", width, role("warning"));
        }
    }

    fn result_rows(&self, rows: &mut Vec<Line<'static>>, width: u16) {
        let muted = role("muted");
        let row = &self.row;
        let Some(job) = &self.job else {
            // The service refused the install, or did not come back for it.
            if let Some(note) = &self.note {
                push_words(rows, note, " ", width, role("text"));
            }
            return;
        };
        push_words(rows, &job.message, " ", width, role("text"));
        let next = match job.phase {
            ModelJobPhase::Installed if row.install.configured => Some(
                "The saved settings already run it for every agent. Measure capacity opens \
                 /probe, which measures the largest context this host holds with it."
                    .to_owned(),
            ),
            ModelJobPhase::Installed => Some(match row.switch {
                ModelSwitch::Setup => format!(
                    "No managed engine is set up: `{}` in a terminal sets one up with it. Copy \
                     setup command copies it.",
                    row.setup
                ),
                ModelSwitch::SettingsNextTurn => "Use for all agents opens /settings on the Model \
                                                  row with it selected. Saving there makes it \
                                                  every agent's default from its next turn, with \
                                                  no restart; a chat can also pick it in /model \
                                                  now."
                    .to_owned(),
                _ => "Use for all agents opens /settings on the Model row with it selected. \
                      Saving there switches every agent to it and restarts the Quip service to \
                      load it."
                    .to_owned(),
            }),
            ModelJobPhase::NeedsTerminal => Some(format!(
                "Try again asks the Quip service again. Copy download command copies `{}` to \
                 run in another terminal; if Hugging Face fails there too, it can continue from \
                 the Pirate Face mirror after a privacy notice, when that fallback is on. The \
                 files already downloaded are kept.",
                row.download
            )),
            ModelJobPhase::Cancelled if job.progress.present_bytes > 0 => {
                Some("Install again continues from the files already downloaded.".into())
            }
            ModelJobPhase::Cancelled => None,
            ModelJobPhase::Failed => match &job.failure {
                Some(failure) if failure.kind == ModelFailureKind::DiskSpace => Some(
                    "Free space there, then choose Try again; the files already downloaded are \
                     kept."
                        .into(),
                ),
                Some(failure) if failure.resumable => {
                    Some("Try again continues from the files already downloaded.".into())
                }
                _ => job.next_step.clone(),
            },
            _ => job.next_step.clone(),
        };
        if let Some(next) = next {
            push_words(rows, &next, " ", width, muted);
        }
    }
}

/// `49.8 GB (12.3 GB of 62.1 GB already here)` and the like.
fn download_line(facts: &crate::settings::InstallFacts) -> String {
    let total = human_bytes(facts.total_bytes);
    match facts.present_bytes {
        None => format!("up to {total}; the files already here could not be checked"),
        Some(0) => total,
        Some(present) if present >= facts.total_bytes => {
            "nothing: every file is here and needs only verifying".into()
        }
        Some(present) => format!(
            "{} ({} of {total} already here)",
            human_bytes(facts.total_bytes - present),
            human_bytes(present)
        ),
    }
}

/// `text` wrapped at its words under `prefix`, as the settings dialogs show
/// text; a word wider than the screen breaks where it must.
fn push_words(rows: &mut Vec<Line<'static>>, text: &str, prefix: &str, width: u16, style: Style) {
    let body = usize::from(width).saturating_sub(prefix.len() + 1).max(1);
    for line in wrap(text, body) {
        push_text(rows, &line, prefix, width, style);
    }
}

/// A label and its value, the value wrapped under itself.
fn push_field(rows: &mut Vec<Line<'static>>, label: &str, value: &str, width: u16, style: Style) {
    let indent = 1 + LABEL_WIDTH;
    let lines = wrap(
        &safe_text(value),
        usize::from(width).saturating_sub(indent + 1).max(16),
    );
    for (index, line) in lines.into_iter().enumerate() {
        let lead = if index == 0 {
            format!(" {label:<width$}", width = LABEL_WIDTH)
        } else {
            " ".repeat(indent)
        };
        rows.push(Line::from(vec![
            Span::styled(lead, role("text")),
            Span::styled(line, style),
        ]));
    }
}

/// How far a job is: the bytes present while downloading, the bytes
/// hashed while verifying.
fn percent(job: &ModelJob) -> u64 {
    let (done, total) = done_of(job);
    if total == 0 {
        return 0;
    }
    (u128::from(done) * 100 / u128::from(total)) as u64
}

fn done_of(job: &ModelJob) -> (u64, u64) {
    let progress = &job.progress;
    let done = if job.phase == ModelJobPhase::Verifying {
        progress.verified_bytes
    } else {
        progress.present_bytes
    };
    (done.min(progress.total_bytes), progress.total_bytes)
}

/// The 40-cell bar and the percentage, narrower on a narrow terminal.
fn bar(job: &ModelJob, width: usize) -> Line<'static> {
    let cells = BAR_CELLS.min(width.saturating_sub(7)).max(1);
    let (done, total) = done_of(job);
    let filled = if total == 0 {
        0
    } else {
        (u128::from(done) * cells as u128 / u128::from(total)) as usize
    };
    Line::from(vec![
        Span::raw(" "),
        Span::styled("█".repeat(filled), role("accent")),
        Span::styled("░".repeat(cells - filled), role("dim")),
        Span::styled(format!(" {}%", percent(job)), role("muted")),
    ])
}

/// `9m` for 9 minutes 50 seconds, `42s`, `1h 05m`: the footer's ETA.
fn short_duration(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        _ => human_duration(seconds),
    }
}

impl App {
    /// Enter on a curated row of `/model`: a running job's progress, a
    /// failed job's result, an install's confirmation, or, for a model this
    /// service cannot install, what installs or switches to it, with the
    /// command copied.
    pub(super) fn catalog_enter(&mut self, actions: &mpsc::Sender<Action>, row: CatalogRow) {
        self.enter_catalog_row(row, true);
        self.send_install_requests(actions);
    }

    /// Open the screen for `row`, with `failed` its failed job's result
    /// rather than the confirmation.
    fn enter_catalog_row(&mut self, row: CatalogRow, failed: bool) {
        if row.job.is_some() || row.installable() {
            self.models.installs.open(row, failed);
            self.status.clear();
        } else if !self.models.installs.supported() && row.install_state() {
            self.catalog_notice(row, Some(older_service_note()));
        } else {
            self.catalog_notice(row, None);
        }
    }

    /// The command that downloads `model` in a terminal, as `/model` names
    /// it, with the config directory a chat started with.
    fn download_command(&self, model: &str) -> String {
        match self.models.catalog.latest.clone().flatten() {
            Some(crate::settings::ModelCatalog::Managed(curated)) => curated
                .models
                .into_iter()
                .find(|entry| entry.id == model)
                .map(|entry| entry.download),
            _ => None,
        }
        .unwrap_or_else(|| format!("quip model download {model}"))
    }

    /// `/model install ID`: the confirmation, or a running job's progress,
    /// once the host has read the curated models again.
    pub(in crate::app) fn model_install_command(
        &mut self,
        id: &str,
        actions: &mpsc::Sender<Action>,
    ) {
        if id.is_empty() || id.contains(char::is_whitespace) {
            self.status = "Usage: /model install ID".into();
            return;
        }
        self.models.installs.pending_open = Some(id.to_owned());
        if self.read_model_catalog() {
            self.status = "Checking downloaded models…".into();
        } else {
            self.open_pending_install();
        }
        self.send_install_requests(actions);
    }

    /// Open what `/model install ID` asked for, from the newest catalog.
    pub(super) fn open_pending_install(&mut self) {
        use crate::settings::ModelCatalog;
        let Some(id) = self.models.installs.pending_open.take() else {
            return;
        };
        self.status.clear();
        let view = self.models.installs.panel_view();
        let row = match self.models.catalog.latest.clone() {
            None => {
                self.status = format!(
                    "Could not read the curated models; /model install {} tries again.",
                    safe_text(&id)
                );
                return;
            }
            Some(None) => {
                self.status = "Quip offers no curated models to install on this platform.".into();
                return;
            }
            Some(Some(ModelCatalog::ExternalEndpoint)) => {
                self.status = "Models are managed by your inference server.".into();
                return;
            }
            Some(Some(ModelCatalog::Managed(curated))) => curated
                .models
                .iter()
                .find(|model| model.id == id)
                .map(|model| super::catalog_row(model, &curated.switch, &view)),
        };
        let Some(row) = row else {
            self.status = format!(
                "{} is not a curated model for this platform; /model lists them under Available.",
                safe_text(&id)
            );
            return;
        };
        // The command asks to install, so a failed job's result gives way
        // to the confirmation.
        self.enter_catalog_row(row, false);
    }

    /// A key while an install screen shows.
    pub(in crate::app) fn install_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        let installs = &mut self.models.installs;
        let Some(screen) = &mut installs.screen else {
            return;
        };
        match screen.key(key, &mut installs.outbox, &self.keymap) {
            Effect::Stay => {}
            Effect::Close => {
                installs.screen = None;
                self.status.clear();
                self.refresh_panel_installs();
            }
            Effect::Closed(status) => {
                installs.screen = None;
                self.status = status;
                self.refresh_panel_installs();
            }
            Effect::Hide => {
                // `/model` closes too, so the footer shows the progress.
                // The status names the ID, short enough for 80 columns.
                let id = screen.row.id.clone();
                let model = safe_text(&id);
                let started = screen.job.is_some();
                let request = screen.request.is_some();
                let paused = screen.paused();
                installs.screen = None;
                self.models.modal = None;
                self.status = if paused {
                    format!("{model} stays paused; the footer shows it.")
                } else if started {
                    format!("{model} keeps installing in the Quip service; the footer shows it.")
                } else if request {
                    installs.waiting.retain(|waiting| *waiting != id);
                    installs.waiting.push(id);
                    format!("{model} installs once the Quip service answers; the footer shows it.")
                } else {
                    String::new()
                };
            }
            Effect::UseForAll(model) => {
                if self.open_settings_model(&model) {
                    self.models.installs.screen = None;
                }
            }
            Effect::Measure => {
                self.models.installs.screen = None;
                self.models.modal = None;
                self.open_probe_plan(actions);
            }
            Effect::Copy { command, notice } => {
                // `/model` closes too, so the notice shows, as Enter's copy
                // on a row leaves it.
                installs.screen = None;
                installs.outbox.push(Action::CopyText(command));
                self.models.modal = None;
                self.status.clear();
                self.notice(safe_text(&notice));
            }
        }
        self.send_install_requests(actions);
    }

    /// The install screen's rows, when one shows.
    pub(in crate::app) fn install_rows(
        &self,
        width: u16,
        height: u16,
    ) -> Option<Vec<Line<'static>>> {
        let installs = &self.models.installs;
        let screen = installs.screen.as_ref()?;
        Some(screen.rows(width, height, installs.away.as_deref(), &self.keymap))
    }

    /// The jobs, or what became of a request about them. A job this
    /// terminal saw running that ends with no screen showing it, as one
    /// kept in the background or started elsewhere, says how it ended.
    pub(in crate::app) fn model_jobs_update(&mut self, update: ModelJobsUpdate) {
        let installs = &self.models.installs;
        let before: Vec<_> = installs
            .jobs
            .iter()
            .filter(|job| running(job.phase))
            .map(|job| job.id)
            .collect();
        // The screen's job ends on the screen, or with its own status.
        let followed = installs
            .screen
            .as_ref()
            .and_then(|screen| screen.job.as_ref())
            .map(|job| job.id);
        let said = self.models.installs.update(update);
        let installs = &self.models.installs;
        let ended: Vec<ModelJob> = installs
            .jobs
            .iter()
            .filter(|job| before.contains(&job.id) && !running(job.phase))
            .cloned()
            .collect();
        let gone = before
            .iter()
            .any(|id| !installs.jobs.iter().any(|job| job.id == *id));
        let shown = installs
            .screen
            .as_ref()
            .and_then(|screen| screen.job.as_ref())
            .map(|job| job.id);
        // A job that ended changed the files: the panel reads them again.
        if (gone || !ended.is_empty()) && self.models.modal.is_some() {
            self.read_model_catalog();
        }
        let notices: Vec<String> = ended
            .iter()
            .filter(|job| Some(job.id) != followed && Some(job.id) != shown)
            .filter_map(|job| ended_notice(job, &self.download_command(&job.model)))
            .collect();
        match said {
            Some(Said::Older(row, state)) => self.catalog_notice(*row, Some(state)),
            Some(Said::Status(status)) => self.status = safe_text(&status),
            Some(Said::Notice(notice)) => self.install_notice(&notice),
            None => {}
        }
        for notice in notices {
            self.install_notice(&notice);
        }
        self.refresh_panel_installs();
    }

    /// Say how something the user started ended, as a transcript notice,
    /// which wraps at words and stays; it shows above `/model` too, whose
    /// row says the same.
    fn install_notice(&mut self, notice: &str) {
        self.notice(safe_text(notice));
    }

    /// Show the jobs in `/model`'s list.
    pub(super) fn refresh_panel_installs(&mut self) {
        let view = self.models.installs.panel_view();
        if let Some(modal) = &mut self.models.modal {
            modal.installs = view;
        }
    }

    /// Ask for the jobs once a chat is open, tell the worker whether a
    /// progress screen shows, and send what keys and updates queued. A
    /// command to copy goes as an explicit copy of a selection does: one at
    /// a time, with the same flashes.
    pub(in crate::app) fn send_install_requests(&mut self, actions: &mpsc::Sender<Action>) {
        let installs = &mut self.models.installs;
        if !installs.asked && self.session.is_some() && self.paths.is_some() {
            installs.asked = true;
            installs.outbox.push(Action::ModelJobs(ModelJobs::Check));
        }
        let watching = installs.watching();
        if watching != installs.fast {
            installs.fast = watching;
            installs
                .outbox
                .push(Action::ModelJobs(ModelJobs::Watch(watching)));
        }
        for action in std::mem::take(&mut installs.outbox) {
            match action {
                Action::CopyText(text) => {
                    self.copy_text(text, Some(CopySource::Command), actions);
                }
                action => {
                    let _ = actions.try_send(action);
                }
            }
        }
    }

    /// Read the jobs again, as when `/model` opens.
    pub(super) fn check_model_jobs(&mut self) {
        if self.paths.is_some() {
            self.models.installs.asked = true;
            self.models
                .installs
                .outbox
                .push(Action::ModelJobs(ModelJobs::Check));
        }
    }

    /// The footer's `models` segment while a job runs.
    pub(in crate::app) fn model_jobs_footer(&self) -> Option<String> {
        self.models.installs.footer()
    }
}

/// How a job that ended with no screen showing it ended, and what to do
/// next in this terminal: `download` downloads the model in another one.
fn ended_notice(job: &ModelJob, download: &str) -> Option<String> {
    let (model, message) = (&job.model, job.message.trim_end());
    Some(match job.phase {
        ModelJobPhase::Installed => match &job.next_step {
            Some(next) => format!("{message} {next}"),
            None => message.to_owned(),
        },
        ModelJobPhase::NeedsTerminal => format!(
            "{model} did not install: {message} /model install {model} asks the service again, \
             or run `{download}` in another terminal; if Hugging Face fails there too, it can \
             continue from the Pirate Face mirror after a privacy notice, when that fallback is \
             on."
        ),
        ModelJobPhase::Failed => {
            let next = match &job.failure {
                Some(failure) if failure.kind == ModelFailureKind::DiskSpace => Some(format!(
                    "Free space there, then /model install {model} tries again; the files \
                     already downloaded are kept."
                )),
                Some(failure) if failure.resumable => Some(format!(
                    "/model install {model} tries again, continuing from the files already \
                     downloaded."
                )),
                _ => job.next_step.clone(),
            };
            match next {
                Some(next) => format!("{model} did not install: {message} {next}"),
                None => format!("{model} did not install: {message}"),
            }
        }
        ModelJobPhase::Cancelled if job.progress.present_bytes > 0 => format!(
            "The install of {model} stopped: {message} /model install {model} continues from \
             the files already downloaded."
        ),
        ModelJobPhase::Cancelled => format!("The install of {model} stopped: {message}"),
        _ => return None,
    })
}

impl CatalogRow {
    /// Whether confirmation installs the model through the service: the service
    /// may take installs, and its files are not all verified yet.
    pub(super) fn installable(&self) -> bool {
        self.installs
            && !matches!(self.switch, ModelSwitch::UnreadableSettings { .. })
            && self.install_state()
    }

    /// Whether the row's state is one an install changes: nothing or part
    /// of it here, files without a receipt, or files that could not be
    /// checked. An earlier install's copy is reused without a download.
    pub(super) fn install_state(&self) -> bool {
        matches!(
            self.state,
            CatalogModelState::NotDownloaded
                | CatalogModelState::Partial(_)
                | CatalogModelState::Unverified
                | CatalogModelState::Unknown(_)
        )
    }

    /// The row's short state while a job runs, as `downloading 23%`, or
    /// `paused 19%`.
    pub(super) fn job_state(job: &ModelJob) -> String {
        match job.phase {
            ModelJobPhase::Downloading => format!("downloading {}%", percent(job)),
            ModelJobPhase::Verifying => format!("verifying {}%", percent(job)),
            ModelJobPhase::Paused => format!("paused {}%", percent(job)),
            ModelJobPhase::Checking => "checking".into(),
            _ => "queued".into(),
        }
    }

    /// The failed job a row shows: its model's newest, while nothing
    /// installs it.
    pub(super) fn shown_failure(&self) -> Option<&ModelJob> {
        self.failed
            .as_ref()
            .filter(|_| self.job.is_none() && self.install_state())
    }

    /// What the panel says under the list for an installable row, or
    /// whose job runs or failed.
    pub(super) fn install_detail(&self, confirm: &str) -> String {
        let (name, size) = (&self.name, &self.size);
        if let Some(job) = &self.job {
            if job.phase == ModelJobPhase::Paused {
                return format!(
                    "{} {confirm} shows it, with Resume to continue the install.",
                    job.message.trim_end()
                );
            }
            return format!("{} {confirm} shows its progress.", job.message.trim_end());
        }
        if let Some(job) = self.shown_failure() {
            return format!(
                "{} {confirm} shows what to do next.",
                job.message.trim_end()
            );
        }
        let install = match &self.state {
            CatalogModelState::Partial(present) => format!(
                "{name} is partly downloaded, {present} of {size}. {confirm} finishes the install \
                 through the Quip service, continuing from the files already here."
            ),
            CatalogModelState::Unverified => format!(
                "{name} is downloaded but not verified. {confirm} verifies it through the Quip \
                 service, with no download."
            ),
            CatalogModelState::Unknown(reason) => format!(
                "Quip could not check the files of {name} ({reason}). {confirm} installs it through \
                 the Quip service, which checks them first."
            ),
            _ => format!(
                "{confirm} installs {name} through the Quip service, which downloads {size} from \
                 Hugging Face and verifies it."
            ),
        };
        let then = match &self.switch {
            ModelSwitch::Setup => format!(
                "Then `{}` in a terminal sets up Quip's managed engine with it.",
                self.setup
            ),
            _ => "Then choose it in /settings on the Model row to switch every chat to it.".into(),
        };
        format!("{install} {then}")
    }
}
