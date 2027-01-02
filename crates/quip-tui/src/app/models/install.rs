//! `/model`'s install screens (model-install MIA6a: design section 6.2 as
//! the revision for main has it).
//!
//! Local and connected pickers use the daemon's download jobs. Over SSH
//! no recovery action can copy a command or transfer files to the client.
//!
//! Enter on an Available row, or `/model install ID`, opens "Install
//! model": the model's name and ID, the repository and commit its files
//! come from, what is left to download and what is already here, the free
//! disk space after the install, the license when the catalog names one and,
//! on Linux, the one quantization Quip offers. Install asks the Quip service
//! for a job, which downloads the model from Hugging Face only and verifies
//! it. The screen then follows the job, "Downloading model" and "Verifying
//! model", with its message, a 40-cell bar and the bytes, rate and ETA.
//! Esc and Done close just the progress screen. Stop asks for confirmation.
//! No and Esc return to progress. Yes stops the job and keeps its files.
//! Keep in background closes the screen and the panel, leaving progress
//! in the footer. Ctrl+C does the same immediately. The job belongs to
//! the service, so quitting the terminal leaves it running,
//! and `/model` shows it again: its row says how far it is, and Enter opens
//! its progress.
//!
//! The result can switch this chat once the service lists the new model.
//! "Set as default" opens `/settings`
//! on the Model row with the model selected. With a managed engine, chats
//! without their own model follow the saved default from their next turn.
//! Older services may need to restart. Without a managed engine the setup
//! command is copied instead. "Measure capacity" requires the engine's
//! probe target to match the saved default. When a terminal download can
//! work around a Hugging Face failure through the Pirate Face mirror, which the
//! service never uses, "Try again" asks the service again. "Download in
//! this terminal" runs the host's cancellable fetch with its privacy notice
//! and countdown. "Copy download command" leaves that choice for later.
//! A job that ends with no screen showing it, as one kept in the
//! background, leaves a notice with how it ended and what to do next, and
//! `/model` shows a failed one on its row, where Enter opens its result. A
//! service from before model jobs keeps `/model`'s earlier Enter, which
//! copies the download command, and says the service is older.
//!
//! A job paused with `quip model pause` (MIA2b) keeps its progress screen,
//! titled "Install paused". Resume puts it back in the queue. Done or
//! Esc leaves it paused. Stop asks before ending it. The footer and its `/model`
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
    settings::{CatalogModel, CatalogModelState, InstallFacts},
    transcript::safe_text,
};
use crossterm::event::KeyEvent;
#[cfg(test)]
use crossterm::event::{KeyCode, KeyModifiers};
use quip_types::{
    ChatModelChange, CommandId, LocalReceipt, ModelFailureKind, ModelInstallRequest, ModelJob,
    ModelJobId, ModelJobPhase,
    models::{human_bytes, human_duration},
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::{cell::Cell, collections::VecDeque};
use tokio::sync::mpsc;

#[cfg(test)]
use super::tests::role;
#[cfg(not(test))]
use crate::palette::role;

mod terminal;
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
    /// Actions awaiting a worker slot, retried in order on ticks and updates.
    outbox: VecDeque<Action>,
    /// Commands are copied once, on the current interaction. Never retry a
    /// clipboard write later over a newer selection.
    pub(super) copy_command: Option<String>,
    /// What a screen waiting for the service says while it is away.
    away: Option<String>,
    /// The jobs were asked for once a chat was open.
    asked: bool,
    /// Last Watch sent. A full channel only needs the latest desired speed.
    fast: bool,
    /// `/model install ID` waits for the host's read of the catalog.
    pub(super) pending_open: Option<String>,
    /// Unanswered requests whose screens closed, oldest first. Reopening
    /// progress must follow the same command, including for Stop.
    waiting: Vec<ModelInstallRequest>,
    /// Only the background action that wrote the status may clear it.
    background: Option<(Background, String)>,
    /// A list can report a finished job before the install receipt identifies
    /// it. Remember what the terminal has already done for that job.
    early_results: std::collections::HashMap<ModelJobId, EarlyResult>,
    /// A control can outlive its progress screen. Stop and Resume can
    /// both be outstanding for one job while the worker is busy.
    pending_stops: std::collections::HashSet<ModelJobId>,
    pending_resumes: std::collections::HashSet<ModelJobId>,
}

/// Track an individual settings choice across backgrounding and receipts.
#[derive(Clone, Copy)]
pub(in crate::app) enum SettingsDownload {
    Request(CommandId),
    Job(ModelJobId),
}

enum EarlyResult {
    Refreshed,
    Announced,
}

enum Background {
    Waiting(CommandId),
    Job { id: ModelJobId, paused: bool },
}

/// What `/model`'s list shows of the jobs.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct PanelView {
    /// Connected clients use only the service for downloads.
    pub(super) remote: bool,
    /// The service may take installs: it has not said it cannot.
    pub(super) installs: bool,
    /// The jobs that still run, newest first.
    pub(super) jobs: Vec<ModelJob>,
    /// Each model's newest job when it failed, newest first.
    pub(super) failed: Vec<ModelJob>,
}

/// Jobs without a destination can still be waiting for the model lock.
/// A terminal download must always have a reviewed destination.
fn matches_job(job: &ModelJob, model: &str, facts: &InstallFacts) -> bool {
    job.model == model
        && match &job.destination {
            Some(directory) => facts.destination.as_ref() == Some(directory),
            None => job.phase != ModelJobPhase::NeedsTerminal,
        }
}

impl PanelView {
    fn matches(&self, job: &ModelJob, model: &CatalogModel) -> bool {
        // Remote controls address the daemon's job ID. The terminal
        // cannot compare or act on remote destination paths.
        if self.remote {
            job.model == model.id
        } else {
            matches_job(job, &model.id, &model.install)
        }
    }

    pub(super) fn job(&self, model: &CatalogModel) -> Option<&ModelJob> {
        self.jobs.iter().find(|job| self.matches(job, model))
    }

    pub(super) fn failed(&self, model: &CatalogModel) -> Option<&ModelJob> {
        self.failed.iter().find(|job| self.matches(job, model))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Local,
    Remote,
    /// The settings picker supplied only a model ID. Its screen can never
    /// retry against a path or use a terminal command, even if the draft closes.
    Settings,
}

/// An install screen over `/model` or `/settings`.
pub(in crate::app) struct Screen {
    row: CatalogRow,
    origin: Origin,
    view: View,
    selected: usize,
    /// The job the screen follows, as last read.
    job: Option<ModelJob>,
    /// A terminal transfer belongs to this screen. It never changes the
    /// service's job or takes the service's background path.
    transfer: Option<terminal::Transfer>,
    installed_here: Option<String>,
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

#[derive(Debug, PartialEq, Eq)]
enum View {
    Confirm,
    Progress,
    Stop,
    /// The service no longer lists this job. Its outcome is unknown.
    Missing,
    Result(Cell<ResultFocus>),
}

/// Until the first layout, navigation and confirmation still belong to
/// the previous screen. A preferred starting row is not a visible choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ResultFocus {
    #[default]
    First,
    Done,
    Shown(Choice),
}

/// What the daemon serves and what the host's current settings allow.
/// An installed job alone says neither.
#[derive(Clone, Copy, Default)]
struct Installed {
    terminal: TerminalAction,
    switch_chat: bool,
    context: Option<(u64, LocalReceipt)>,
    default: Option<DefaultAction>,
    probe_hint: Option<&'static str>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum TerminalAction {
    #[default]
    CopyOnly,
    Download,
    ReviewDestination,
    Superseded,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DefaultAction {
    Set { restart: bool },
    Measure,
    Setup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
    Install,
    Back,
    Yes,
    No,
    Background,
    Stop,
    SwitchChat,
    SetDefault,
    CopySetup,
    Measure,
    TryAgain,
    DownloadHere,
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
    /// Apply only this model to this chat.
    SwitchChat(String),
    /// Open `/settings` on the Model row with this model.
    SetDefault(String),
    DownloadHere,
    /// Open the hardware probe's plan for this model.
    Measure(String),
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
    fn clear_stale_status(&mut self, status: &mut String) {
        let Some((source, message)) = &self.background else {
            return;
        };
        if status != message {
            self.background = None;
            return;
        }
        let current = match source {
            Background::Waiting(id) => self.waiting.iter().any(|r| r.command_id == *id),
            Background::Job { id, paused } => self.jobs.iter().any(|job| {
                job.id == *id
                    && running(job.phase)
                    && (job.phase == ModelJobPhase::Paused) == *paused
            }),
        };
        if !current {
            status.clear();
            self.background = None;
        }
    }

    pub(super) fn installed_result(&self) -> Option<&str> {
        let screen = self.screen.as_ref()?;
        if screen.installed_here.is_some() {
            return Some(&screen.row.id);
        }
        let job = screen.job.as_ref()?;
        (matches!(screen.view, View::Result(_))
            && job.phase == ModelJobPhase::Installed
            && job.model == screen.row.id)
            .then_some(job.model.as_str())
    }

    /// The service may take installs.
    pub(super) fn supported(&self) -> bool {
        self.support != Support::Older
    }

    /// Send `action` to the worker with the next requests.
    pub(super) fn queue(&mut self, action: Action) {
        // Reopening the panel while the worker is busy needs only one
        // fresh inventory and job list. Never combine control requests.
        match &action {
            Action::ModelJobs(ModelJobs::Check) => self
                .outbox
                .retain(|item| !matches!(item, Action::ModelJobs(ModelJobs::Check))),
            Action::ReadChatModels(id) => self
                .outbox
                .retain(|item| !matches!(item, Action::ReadChatModels(other) if other == id)),
            _ => {}
        }
        self.outbox.push_back(action);
    }

    pub(super) fn panel_view(&self, remote: bool) -> PanelView {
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
            remote,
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
            let request = self.waiting.first()?;
            return Some(format!("models: {} waits for the service", request.model));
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
    fn open(&mut self, row: CatalogRow, failed: bool, origin: Origin) {
        let running_job = row.job.clone().or_else(|| {
            self.jobs
                .iter()
                .find(|job| matches_job(job, &row.id, &row.install) && running(job.phase))
                .cloned()
        });
        let request = self
            .waiting
            .iter()
            .position(|request| request.model == row.id)
            .map(|index| self.waiting.remove(index));
        let (view, job) = match running_job {
            _ if request.is_some() => (View::Progress, None),
            Some(job) => (View::Progress, Some(job)),
            None => match row.failed.clone().filter(|_| failed) {
                Some(job) => (View::Result(Cell::default()), Some(job)),
                None => (View::Confirm, None),
            },
        };
        self.screen = Some(Screen {
            row,
            origin,
            view,
            selected: 0,
            stopping: job
                .as_ref()
                .is_some_and(|job| self.pending_stops.contains(&job.id)),
            resuming: job
                .as_ref()
                .is_some_and(|job| self.pending_resumes.contains(&job.id)),
            job,
            transfer: None,
            installed_here: None,
            request,
            still_paused: false,
            note: None,
            note_clears: false,
        });
    }

    fn start_download(&mut self) {
        if let Some(screen) = &mut self.screen
            && screen.view == View::Confirm
        {
            screen.install(&mut self.outbox);
        }
    }

    /// Only the matching receipt confirms verification. An unanswered
    /// request or active job remains pending even after its screen closes.
    pub(in crate::app) fn settings_download_result(
        &self,
        model: &str,
        download: SettingsDownload,
    ) -> Option<bool> {
        match download {
            SettingsDownload::Request(id) => {
                let pending = self
                    .waiting
                    .iter()
                    .chain(
                        self.screen
                            .iter()
                            .filter_map(|screen| screen.request.as_ref()),
                    )
                    .any(|request| request.command_id == id && request.model == model);
                (!pending).then_some(false)
            }
            SettingsDownload::Job(id) => match self
                .jobs
                .iter()
                .find(|job| job.id == id && job.model == model)
            {
                Some(job) if running(job.phase) => None,
                Some(job) => Some(job.phase == ModelJobPhase::Installed),
                None => Some(false),
            },
        }
    }

    fn update(&mut self, update: ModelJobsUpdate) -> Option<Said> {
        match update {
            ModelJobsUpdate::Jobs(jobs) => {
                self.support = Support::Yes;
                // Only a full list can retire a job without its final state.
                // A replacement for the same model has its own controls.
                let listed = |id: &ModelJobId| jobs.iter().any(|job| job.id == *id);
                self.pending_stops.retain(listed);
                self.pending_resumes.retain(listed);
                self.outbox.retain(|action| match action {
                    Action::ModelJobs(ModelJobs::Cancel(id) | ModelJobs::Resume(id)) => listed(id),
                    _ => true,
                });
                if let Some(screen) = &mut self.screen
                    && matches!(screen.view, View::Progress | View::Stop)
                    && screen.job.as_ref().is_some_and(|job| !listed(&job.id))
                {
                    screen.job = None;
                    screen.view = View::Missing;
                    screen.selected = 0;
                    screen.stopping = false;
                    screen.resuming = false;
                    screen.still_paused = false;
                    screen.note = None;
                    screen.note_clears = false;
                }
                self.jobs = jobs;
                self.answered();
                self.follow()
            }
            ModelJobsUpdate::InstallJob(command_id, job) => {
                if let Some(screen) = &mut self.screen
                    && screen
                        .request
                        .as_ref()
                        .is_some_and(|r| r.command_id == command_id)
                {
                    screen.request = None;
                    // A receipt can join a job another terminal started.
                    // An Enter meant to withdraw the pending request must
                    // never confirm stopping the now identified job.
                    if screen.view == View::Stop && screen.selected == 0 {
                        screen.selected = 1;
                    }
                    screen.stopping = self.pending_stops.contains(&job.id);
                    screen.resuming = self.pending_resumes.contains(&job.id);
                    screen.job = Some((*job).clone());
                } else {
                    self.waiting
                        .retain(|request| request.command_id != command_id);
                }
                self.record_job(*job)
            }
            ModelJobsUpdate::Job(job) => {
                // A control reply can arrive on another connection after
                // a full list dropped its target. It isn't an install receipt.
                if self.support == Support::Yes && !self.jobs.iter().any(|known| known.id == job.id)
                {
                    return None;
                }
                self.pending_resumes.remove(&job.id);
                if let Some(screen) = &mut self.screen
                    && screen.job.as_ref().is_some_and(|known| known.id == job.id)
                    && std::mem::take(&mut screen.resuming)
                {
                    screen.still_paused = job.phase == ModelJobPhase::Paused;
                }
                self.record_job(*job)
            }
            ModelJobsUpdate::Older { state, rejected } => {
                self.support = Support::Older;
                self.jobs.clear();
                // An install still in the UI outbox was not part of this refusal.
                let waiting: Vec<_> = self
                    .waiting
                    .extract_if(.., |request| rejected.contains(&request.command_id))
                    .map(|request| request.model)
                    .collect();
                if self
                    .screen
                    .as_ref()
                    .and_then(|screen| screen.request.as_ref())
                    .is_some_and(|request| rejected.contains(&request.command_id))
                {
                    let screen = self.screen.take()?;
                    if screen.origin == Origin::Settings {
                        return Some(Said::Status(
                            "Update Quip on the model host to download from /settings.".into(),
                        ));
                    }
                    return Some(Said::Older(Box::new(screen.row), state));
                }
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
            ModelJobsUpdate::InstallFailed { command_id, reason } => {
                if let Some(screen) = &mut self.screen
                    && screen
                        .request
                        .as_ref()
                        .is_some_and(|r| r.command_id == command_id)
                {
                    screen.request = None;
                    screen.view = View::Result(Cell::default());
                    screen.selected = 0;
                    screen.note = Some(reason);
                    screen.note_clears = false;
                    return None;
                }
                // A forgotten request no longer owns a screen or a notice.
                let index = self
                    .waiting
                    .iter()
                    .position(|request| request.command_id == command_id)?;
                self.waiting.remove(index);
                Some(Said::Notice(reason))
            }
            ModelJobsUpdate::CancelFailed { job, reason, away } => {
                self.pending_stops.remove(&job);
                if let Some(screen) = &mut self.screen
                    && screen.stopping
                    && screen.job.as_ref().is_some_and(|known| known.id == job)
                {
                    screen.stopping = false;
                    screen.note = Some(reason);
                    screen.note_clears = away;
                    None
                } else {
                    Some(Said::Status(reason))
                }
            }
            ModelJobsUpdate::ResumeFailed { job, reason, away } => {
                self.pending_resumes.remove(&job);
                if let Some(screen) = &mut self.screen
                    && screen.resuming
                    && screen.job.as_ref().is_some_and(|known| known.id == job)
                {
                    screen.resuming = false;
                    screen.note = Some(reason);
                    screen.note_clears = away;
                    None
                } else {
                    Some(Said::Status(reason))
                }
            }
        }
    }

    /// Job membership follows the service's job ID. Receipt ownership
    /// above is independent of which model happens to be visible.
    fn record_job(&mut self, job: ModelJob) -> Option<Said> {
        self.support = Support::Yes;
        self.answered();
        match self.jobs.iter_mut().find(|known| known.id == job.id) {
            Some(known) => *known = job,
            None => self.jobs.insert(0, job),
        }
        self.follow()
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
    /// with what is kept. If a result replaces the Stop question or a
    /// selected progress action, Enter must not start an unrelated action.
    fn follow(&mut self) -> Option<Said> {
        // A job can finish before the control replies arrive.
        for job in self.jobs.iter().filter(|job| job.phase.is_finished()) {
            self.pending_stops.remove(&job.id);
            self.pending_resumes.remove(&job.id);
        }
        let screen = self.screen.as_mut()?;
        if let Some(job) = &screen.job
            && let Some(newer) = self.jobs.iter().find(|known| known.id == job.id)
        {
            screen.job = Some(newer.clone());
        }
        let job = screen.job.as_ref()?;
        if job.phase.is_finished() {
            screen.resuming = false;
        }
        if job.phase != ModelJobPhase::Paused {
            screen.still_paused = false;
        }
        let choosing = screen.view == View::Stop || screen.selected != 0 || screen.stopping;
        // If Resume disappeared while selected, stay on Done even if
        // another client pauses the job again before the next key.
        if screen.view == View::Progress && screen.selected >= screen.progress_choices().len() {
            screen.selected = 0;
        }
        if running(job.phase) || !matches!(screen.view, View::Progress | View::Stop) {
            return None;
        }
        if screen.stopping && job.phase == ModelJobPhase::Cancelled {
            let said = job.message.clone();
            self.screen = None;
            return Some(Said::Status(said));
        }
        screen.view = View::Result(Cell::new(if choosing {
            ResultFocus::Done
        } else {
            ResultFocus::First
        }));
        screen.stopping = false;
        screen.note = None;
        screen.note_clears = false;
        screen.selected = 0;
        None
    }
}

impl Screen {
    /// The row belongs to this screen. Both the live catalog and the
    /// service's job can move together while a result stays open.
    fn reviewed_destination(&self, job: &ModelJob) -> Option<&std::path::Path> {
        let path = self.row.install.destination.as_deref()?;
        (path.is_absolute() && job.model == self.row.id && job.destination.as_deref() == Some(path))
            .then_some(path)
    }

    fn review_destination(&self) -> String {
        format!(
            "The download location changed or is unavailable. Review the location and free space with /model install {}.",
            safe_text(&self.row.id)
        )
    }

    fn name(&self) -> &str {
        &self.row.name
    }

    /// Whether the screen's job is paused.
    fn paused(&self) -> bool {
        self.job
            .as_ref()
            .is_some_and(|job| job.phase == ModelJobPhase::Paused)
    }

    // Done and Stop keep their positions when another client changes the
    // job. A change to the job always requires moving away from Done.
    fn progress_choices(&self) -> &'static [Choice] {
        if self.stopping {
            &[Choice::Done]
        } else if self.paused() {
            &[Choice::Done, Choice::Stop, Choice::Resume]
        } else {
            &[Choice::Done, Choice::Stop]
        }
    }

    fn choices(&self, installed: Installed) -> Vec<Choice> {
        match self.view {
            View::Confirm => vec![Choice::Install, Choice::Back],
            View::Progress => self.progress_choices().to_vec(),
            View::Stop => vec![Choice::Yes, Choice::No, Choice::Background],
            View::Missing => vec![Choice::Done],
            View::Result(_)
                if self.origin == Origin::Settings
                    || installed.terminal == TerminalAction::Superseded =>
            {
                vec![Choice::Done]
            }
            View::Result(_) => {
                let mut choices = Vec::new();
                match self.job.as_ref() {
                    Some(job)
                        if job.phase == ModelJobPhase::Installed
                            || self.installed_here.is_some() =>
                    {
                        if installed.switch_chat {
                            choices.push(Choice::SwitchChat);
                        }
                        if let Some(action) = installed.default {
                            choices.push(match action {
                                DefaultAction::Setup => Choice::CopySetup,
                                DefaultAction::Measure => Choice::Measure,
                                DefaultAction::Set { .. } => Choice::SetDefault,
                            });
                        }
                    }
                    // Hugging Face may answer the service next time, as after
                    // a dropped connection; else the terminal's download may
                    // get around it.
                    Some(job) if job.phase == ModelJobPhase::NeedsTerminal => {
                        if installed.terminal == TerminalAction::ReviewDestination {
                            return vec![Choice::Done];
                        }
                        choices.push(Choice::TryAgain);
                        if installed.terminal == TerminalAction::Download {
                            choices.push(Choice::DownloadHere);
                        }
                        if self.origin == Origin::Local && !self.row.download.is_empty() {
                            choices.push(Choice::CopyDownload);
                        }
                    }
                    Some(job)
                        if installed.terminal != TerminalAction::ReviewDestination
                            && (job.phase == ModelJobPhase::Cancelled
                                || (job.phase == ModelJobPhase::Failed
                                    && job
                                        .failure
                                        .as_ref()
                                        .is_some_and(|failure| failure.resumable))) =>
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
            Choice::Stop => "Stop",
            Choice::SwitchChat => "Switch this chat",
            Choice::SetDefault => "Set as default",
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
            Choice::DownloadHere => "Download in this terminal",
            Choice::CopyDownload => "Copy download command",
            Choice::Resume => "Resume",
            Choice::Done => "Done",
        }
    }

    /// Send the install, or send it again after a failure or a stop, with
    /// a new command ID.
    fn install(&mut self, outbox: &mut VecDeque<Action>) {
        let request = ModelInstallRequest {
            command_id: CommandId::new(),
            model: self.row.id.clone(),
        };
        let retry = if let Some(job) = &self.job {
            let Some(destination) = self.reviewed_destination(job) else {
                return;
            };
            Some((job.id, destination.to_owned()))
        } else {
            None
        };
        outbox.push_back(Action::ModelJobs(ModelJobs::Install(
            request.clone(),
            retry,
        )));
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

    /// The first layout and subsequent keys share one selection. If that
    /// action disappears, stay on Done even if it comes back later.
    fn selected_index(&self, choices: &[Choice]) -> usize {
        let last = choices.len().saturating_sub(1);
        let View::Result(selected) = &self.view else {
            return self.selected.min(last);
        };
        let index = match selected.get() {
            ResultFocus::First => 0,
            ResultFocus::Done => last,
            ResultFocus::Shown(choice) => choices
                .iter()
                .position(|item| *item == choice)
                .unwrap_or(last),
        };
        selected.set(ResultFocus::Shown(choices[index]));
        index
    }

    fn key(
        &mut self,
        key: KeyEvent,
        outbox: &mut VecDeque<Action>,
        keys: &Keymap,
        installed: Installed,
    ) -> Effect {
        let action = keys.selection_with_letters(&key);
        let interrupt = keys.matches(AppClear, &key);
        if action == Some(TuiSelectCancel) || interrupt {
            return match self.view {
                View::Confirm | View::Missing | View::Result(_) => Effect::Close,
                // Ctrl+C keeps the job, so a second one quits Quip and
                // leaves it to the service.
                View::Progress | View::Stop if interrupt => Effect::Hide,
                View::Progress => Effect::Close,
                View::Stop => self.choose(Choice::No, outbox),
            };
        }
        if action.is_none() {
            return Effect::Stay;
        }
        if action == Some(TuiSelectConfirm) && key.kind != crossterm::event::KeyEventKind::Press {
            return Effect::Stay;
        }
        if let View::Result(selected) = &self.view
            && !matches!(selected.get(), ResultFocus::Shown(_))
        {
            return if action == Some(TuiSelectConfirm) {
                Effect::Close
            } else {
                Effect::Stay
            };
        }
        let choices = self.choices(installed);
        let selected = self.selected_index(&choices);
        match action {
            Some(TuiSelectUp) => self.selected = (selected + choices.len() - 1) % choices.len(),
            Some(TuiSelectDown) => self.selected = (selected + 1) % choices.len(),
            Some(TuiSelectPageUp) => self.selected = 0,
            Some(TuiSelectPageDown) => self.selected = choices.len() - 1,
            Some(TuiSelectConfirm) => return self.choose(choices[selected], outbox),
            _ => return Effect::Stay,
        }
        if let View::Result(choice) = &self.view {
            choice.set(ResultFocus::Shown(choices[self.selected]));
        }
        Effect::Stay
    }

    fn choose(&mut self, choice: Choice, outbox: &mut VecDeque<Action>) -> Effect {
        let row = &self.row;
        match choice {
            Choice::TryAgain if self.origin == Origin::Remote => {
                // Remote paths are opaque. Review a new service install by ID
                // instead of sending back a path that wasn't reviewed.
                self.job = None;
                self.view = View::Confirm;
                self.selected = 0;
                self.note = None;
            }
            Choice::Install | Choice::TryAgain => self.install(outbox),
            Choice::Back | Choice::Done => return Effect::Close,
            Choice::Stop => {
                self.view = View::Stop;
                // A second Enter answers No. Yes requires moving again.
                self.selected = 1;
            }
            Choice::Yes => {
                if let Some(job) = &self.job {
                    outbox.push_back(Action::ModelJobs(ModelJobs::Cancel(job.id)));
                    self.stopping = true;
                    self.selected = 0;
                    self.note = None;
                    self.view = View::Progress;
                } else {
                    // A lost reply can hide a running install. The worker
                    // verifies the request before stopping any job.
                    if let Some(request) = self.request.take() {
                        // A request still here never reached the worker.
                        // Withdraw it locally instead of starting it to cancel it.
                        let id = request.command_id;
                        if let Some(index) = outbox.iter().position(|action| {
                            matches!(action, Action::ModelJobs(ModelJobs::Install(r, _)) if r.command_id == id)
                        }) {
                            let _ = outbox.remove(index);
                        } else {
                            outbox.push_back(Action::ModelJobs(ModelJobs::Forget(request)));
                        }
                    }
                    return Effect::Closed(format!(
                        "Requested a stop for the {} install. Check /model for progress.",
                        safe_text(&row.id)
                    ));
                }
            }
            Choice::No => {
                self.view = View::Progress;
                self.selected = 0;
            }
            Choice::Resume => {
                if let Some(job) = &self.job
                    && !self.resuming
                {
                    outbox.push_back(Action::ModelJobs(ModelJobs::Resume(job.id)));
                    self.resuming = true;
                    self.still_paused = false;
                    self.note = None;
                    self.note_clears = false;
                }
            }
            Choice::Background => return Effect::Hide,
            Choice::SwitchChat => return Effect::SwitchChat(row.id.clone()),
            Choice::SetDefault => return Effect::SetDefault(row.id.clone()),
            Choice::DownloadHere => return Effect::DownloadHere,
            Choice::Measure => return Effect::Measure(row.id.clone()),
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
        if self.installed_here.is_some() {
            return "Model installed";
        }
        let phase = self.job.as_ref().map(|job| job.phase);
        match self.view {
            View::Confirm => "Install model",
            View::Missing => "Install status unavailable",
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
            View::Result(_) => match phase {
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
                    "Yes withdraws the request to install {name}. If a download has started, \
                     Quip stops it only if the service confirms this request started it. \
                     No goes back. Keep in background leaves the request active."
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
        installed: Installed,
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
            View::Missing => push_words(
                &mut rows,
                &format!(
                    "The service stopped listing this install of {}. Check /model for the \
                     latest status.",
                    safe_text(&self.row.id)
                ),
                " ",
                width,
                muted,
            ),
            View::Result(_) => self.result_rows(&mut rows, width, installed),
        }
        let height = usize::from(height);
        let choices = self.choices(installed);
        // Each choice, a blank row between two, and one before them.
        let choice_rows = choices.len() * 2;
        // The hint and the blank row before it.
        let hint_rows = 2;
        if rows.len() + optional.len() + choice_rows + hint_rows <= height {
            rows.extend(optional);
        }
        rows.push(Line::raw(""));
        let options: Vec<String> = choices
            .iter()
            .map(|choice| self.label(*choice).to_owned())
            .collect();
        let selected = self.selected_index(&choices);
        let available = height.saturating_sub(rows.len() + hint_rows).max(1);
        push_choices(
            &mut rows, &options, selected, width, available, accent, muted,
        );
        rows.push(Line::raw(""));
        let label = match self.view {
            View::Stop => "back",
            View::Confirm | View::Progress | View::Missing | View::Result(_) => "close",
        };
        rows.push(hint(
            &[
                (&keys.navigation(), "navigate"),
                (keys.text(TuiSelectConfirm), "select"),
                (keys.compact_cancel("esc"), label),
            ],
            muted,
        ));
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
            (_, free) if self.origin == Origin::Remote => {
                let place = "on the remote host";
                match free {
                    Some(free)
                        if remaining > 0 && free < remaining.saturating_add(facts.margin_bytes) =>
                    {
                        (
                            format!("{} free {place}, insufficient space", human_bytes(free)),
                            role("warning"),
                        )
                    }
                    Some(free) => (format!("{} free {place}", human_bytes(free)), muted),
                    None => (format!("unknown {place}"), muted),
                }
            }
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

    fn result_rows(&self, rows: &mut Vec<Line<'static>>, width: u16, installed: Installed) {
        let muted = role("muted");
        let row = &self.row;
        let Some(job) = &self.job else {
            // The service refused the install, or did not come back for it.
            if let Some(note) = &self.note {
                push_words(rows, note, " ", width, role("text"));
            }
            return;
        };
        let (message, phase) = match &self.installed_here {
            Some(message) => (message, ModelJobPhase::Installed),
            None => (&job.message, job.phase),
        };
        push_words(rows, message, " ", width, role("text"));
        if let Some(note) = &self.note {
            push_words(rows, note, " ", width, role("warning"));
        }
        if let Some((tokens, receipt)) = installed.context {
            let tag = if receipt == LocalReceipt::Fallback {
                " (not measured)"
            } else {
                ""
            };
            push_words(
                rows,
                &format!("Context {} tokens{tag}.", super::grouped(tokens)),
                " ",
                width,
                muted,
            );
        }
        if let Some(hint) = installed.probe_hint {
            push_words(rows, hint, " ", width, muted);
        }
        let next = match phase {
            _ if installed.terminal == TerminalAction::Superseded => Some(
                "A newer install replaced this result. Check /model for the current state.".into(),
            ),
            ModelJobPhase::Installed => installed.default.map(|action| match action {
                DefaultAction::Measure => {
                    "This is the default model. Measure capacity opens the /probe plan.".into()
                }
                DefaultAction::Setup => format!(
                    "No managed engine is set up: `{}` in a terminal sets one up with it. Copy \
                     setup command copies it.",
                    row.setup
                ),
                DefaultAction::Set { restart: false } => "Set as default opens /settings. Select \
                    this model and save. Once the engine lists it, chats without their own model \
                    use it on the next turn."
                    .into(),
                DefaultAction::Set { restart: true } => "Set as default opens /settings. Saving \
                    restarts the Quip service. Chats with their own model keep it."
                    .into(),
            }),
            ModelJobPhase::NeedsTerminal | ModelJobPhase::Cancelled | ModelJobPhase::Failed
                if installed.terminal == TerminalAction::ReviewDestination =>
            {
                Some(self.review_destination())
            }
            ModelJobPhase::NeedsTerminal if self.origin == Origin::Remote => Some(
                "Try again reviews a new download on the remote host. For terminal recovery, run Quip on that host.".into()
            ),
            ModelJobPhase::NeedsTerminal if installed.terminal == TerminalAction::Download => Some(
                "Try again uses the service. Download in this terminal keeps the partial files \
                 and can use Pirate Face if enabled. A privacy notice and five-second countdown \
                 precede any swarm connection. Esc cancels."
                    .into(),
            ),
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
    /// The explicit download shortcut skips Enter's review. A repeated
    /// request for an active install simply reopens its progress.
    pub(super) fn download_catalog_row(&mut self, row: CatalogRow, actions: &mpsc::Sender<Action>) {
        self.enter_catalog_row(row, false);
        self.models.installs.start_download();
        self.send_install_requests(actions);
    }

    /// The settings editor already has the selected catalog ID from the
    /// host. Don't defer the key while a new inventory loads, as its answer
    /// could arrive after the user left the editor.
    pub(in crate::app) fn download_settings_model(
        &mut self,
        model: &'static str,
        actions: &mpsc::Sender<Action>,
    ) {
        let Some(settings) = &mut self.settings else {
            return;
        };
        let installs = &mut self.models.installs;
        if installs.screen.is_some() {
            return;
        }
        if !installs.supported() {
            self.status = "Update Quip on the model host to download from /settings.".into();
            return;
        }
        let row = CatalogRow {
            id: model.to_owned(),
            name: model.to_owned(),
            size: String::new(),
            state: CatalogModelState::NotDownloaded,
            download: String::new(),
            setup: String::new(),
            switch: ModelSwitch::Settings,
            install: InstallFacts::default(),
            installs: true,
            job: installs
                .jobs
                .iter()
                .find(|job| job.model == model && running(job.phase))
                .cloned(),
            failed: None,
        };
        installs.open(row, false, Origin::Settings);
        self.status.clear();
        installs.start_download();
        if let Some(download) = installs.screen.as_ref().and_then(|screen| {
            screen
                .request
                .as_ref()
                .map(|request| SettingsDownload::Request(request.command_id))
                .or_else(|| screen.job.as_ref().map(|job| SettingsDownload::Job(job.id)))
        }) {
            settings.downloading.insert(model, download);
        }
        self.send_install_requests(actions);
        self.refresh_settings_download();
    }

    /// Enter on a curated row of `/model`: a running job's progress, a
    /// failed job's result, an install's confirmation, or, for a model this
    /// service cannot install, what installs or switches to it, with the
    /// command copied.
    pub(super) fn catalog_enter(&mut self, actions: &mpsc::Sender<Action>, row: CatalogRow) {
        if row.can_prepare() {
            self.prepare_chat_model(row.id, actions);
            return;
        }
        self.enter_catalog_row(row, true);
        self.send_install_requests(actions);
    }

    /// Open the screen for `row`, with `failed` its failed job's result
    /// rather than the confirmation.
    fn enter_catalog_row(&mut self, row: CatalogRow, failed: bool) {
        if row.job.is_some() || row.installable()
            // A refusal can arrive while a different request is still
            // in the outbox. Keep that request available to reopen or stop.
            || self.models.installs.waiting.iter().any(|r| r.model == row.id)
        {
            let origin = if self.remote_model_host() {
                Origin::Remote
            } else {
                Origin::Local
            };
            self.models.installs.open(row, failed, origin);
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
        // Like a delayed sign-in selector, a stale install confirmation
        // must never compete with a newer dialog for the next Enter.
        if !self.can_open_delayed_dialog() {
            return;
        }
        self.status.clear();
        let view = self.models.installs.panel_view(self.remote_model_host());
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

    /// Both the reviewed row and the latest catalog must still point at
    /// the job's store. The host checks the settings again under the lock.
    fn terminal_action(&self) -> TerminalAction {
        let Some(screen) = &self.models.installs.screen else {
            return TerminalAction::CopyOnly;
        };
        let Some(job) = &screen.job else {
            return TerminalAction::CopyOnly;
        };
        if screen.origin == Origin::Settings {
            return TerminalAction::ReviewDestination;
        }
        // A second terminal can finish the install and remove it while
        // this result is open. Never retry a superseded job from here.
        if self
            .models
            .installs
            .jobs
            .iter()
            .find(|known| known.model == job.model)
            .is_some_and(|latest| latest.id != job.id && latest.created_at >= job.created_at)
        {
            return TerminalAction::Superseded;
        }
        if screen.origin == Origin::Remote {
            // The only retry offered here is a fresh service confirmation.
            return TerminalAction::CopyOnly;
        }
        let Some(Some(crate::settings::ModelCatalog::Managed(catalog))) =
            &self.models.catalog.latest
        else {
            return TerminalAction::ReviewDestination;
        };
        if screen.reviewed_destination(job).is_none()
            || !catalog
                .models
                .iter()
                .any(|model| matches_job(job, &model.id, &model.install))
        {
            return TerminalAction::ReviewDestination;
        }
        if self.paths.is_some()
            && self
                .settings_source
                .as_ref()
                .is_some_and(|source| source.terminal_download().is_some())
        {
            TerminalAction::Download
        } else {
            TerminalAction::CopyOnly
        }
    }

    /// Use the live inventory for both the visible actions and Enter. A
    /// long download can outlive a settings edit in another terminal.
    fn install_result(&self) -> Installed {
        let Some(id) = self.models.installs.installed_result() else {
            return Installed {
                terminal: self.terminal_action(),
                ..Installed::default()
            };
        };
        let mut result = Installed::default();
        if self
            .models
            .installs
            .screen
            .as_ref()
            .is_some_and(|screen| screen.origin == Origin::Settings)
        {
            // Done returns to the same settings draft, where the user can
            // select the verified model without losing any other edits.
            return result;
        }
        if let Some(state) = self.models.state()
            && let Some(model) = state
                .models
                .iter()
                .find(|model| model.id == id && model.external.is_none())
            && let Some(local) = model.local
        {
            result.switch_chat = state.display.model != id;
            if let Some(context) = &model.context {
                result.context = Some((context.default, local.receipt));
            }
        } else if self
            .models
            .state()
            .is_some_and(|state| state.display.model != id)
            && self.models.catalog.reading.is_none()
            && let Some(Some(crate::settings::ModelCatalog::Managed(catalog))) =
                &self.models.catalog.latest
            && matches!(
                catalog.switch,
                ModelSwitch::SettingsNextTurn | ModelSwitch::Settings
            )
            && catalog.models.iter().any(|row| {
                row.id == id && !row.install.configured && row.state == CatalogModelState::Installed
            })
        {
            result.switch_chat = true;
            result.probe_hint = Some(
                "Switch this chat prepares the host engine if needed. The default stays unchanged.",
            );
        }
        // A download can outlive a default change or a service restart.
        if !self.remote_model_host()
            && self.models.catalog.reading.is_none()
            && let Some(Some(crate::settings::ModelCatalog::Managed(catalog))) =
                &self.models.catalog.latest
            && let Some(model) = catalog.models.iter().find(|model| model.id == id)
        {
            result.default = match catalog.switch {
                ModelSwitch::Setup => Some(DefaultAction::Setup),
                ModelSwitch::UnreadableSettings { .. } => None,
                _ if model.install.configured => match self.probe.model() {
                    Some(target) if target == id => Some(DefaultAction::Measure),
                    target => {
                        result.probe_hint = Some(if target.is_some() {
                            "The engine would measure a different model. Run quip restart, then reopen /model to measure this default."
                        } else {
                            "The service has not confirmed its probe target. Check the plan with /probe."
                        });
                        None
                    }
                },
                _ => Some(DefaultAction::Set {
                    restart: catalog.switch == ModelSwitch::Settings,
                }),
            };
        }
        result
    }

    /// A key while an install screen shows.
    pub(in crate::app) fn install_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        if self.models.preparing.is_some() {
            if self.keymap.matches(TuiSelectCancel, &key) || self.keymap.matches(AppClear, &key) {
                self.models.preparing = None;
                self.status =
                    "Chat switch cancelled. Host preparation may finish in the background.".into();
            }
            return;
        }
        let installed = self.install_result();
        let installs = &mut self.models.installs;
        let Some(screen) = &mut installs.screen else {
            return;
        };
        if let Some(transfer) = &screen.transfer {
            transfer.key(key, &self.keymap);
            return;
        }
        let effect = screen.key(key, &mut installs.outbox, &self.keymap, installed);
        if let Some(job) = &screen.job {
            if screen.stopping {
                installs.pending_stops.insert(job.id);
            }
            if screen.resuming {
                installs.pending_resumes.insert(job.id);
            }
        }
        if matches!(effect, Effect::Close | Effect::Hide)
            && let Some(request) = &screen.request
        {
            installs.waiting.push(request.clone());
        }
        match effect {
            Effect::Stay => {}
            Effect::DownloadHere => {
                if let Some(paths) = &self.paths
                    && !paths.is_remote()
                    && let Some(destination) = screen
                        .job
                        .as_ref()
                        .and_then(|job| job.destination.as_deref())
                    && let Some(host) = self
                        .settings_source
                        .as_ref()
                        .and_then(|source| source.terminal_download())
                {
                    screen.transfer = Some(terminal::Transfer::start(
                        host,
                        paths,
                        &screen.row.id,
                        destination,
                    ));
                    screen.note = None;
                    screen.note_clears = false;
                }
            }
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
                let model = safe_text(&screen.row.id);
                let owner = if let Some(job) = &screen.job {
                    Some(Background::Job {
                        id: job.id,
                        paused: screen.paused(),
                    })
                } else {
                    screen
                        .request
                        .as_ref()
                        .map(|r| Background::Waiting(r.command_id))
                };
                self.status = match owner {
                    Some(Background::Job { paused: true, .. }) => {
                        format!("{model} stays paused; the footer shows it.")
                    }
                    Some(Background::Job { .. }) => format!(
                        "{model} keeps installing in the Quip service; the footer shows it."
                    ),
                    Some(Background::Waiting(_)) => format!(
                        "{model} installs once the Quip service answers; the footer shows it."
                    ),
                    None => String::new(),
                };
                installs.background = owner.map(|source| (source, self.status.clone()));
                installs.screen = None;
                self.models.modal = None;
            }
            Effect::SwitchChat(model) => {
                if self.chat_change_pending() {
                    self.status = "Waiting for the current command receipt.".into();
                } else if !self.models.serves(&model) {
                    self.prepare_chat_model(model, actions);
                } else {
                    self.set_chat_model(actions, ChatModelChange::Model(model));
                    if self.models.saving {
                        self.models.installs.screen = None;
                        self.models.modal = None;
                    }
                }
            }
            Effect::SetDefault(model) => {
                if self.open_settings_model(&model) {
                    self.models.installs.screen = None;
                }
            }
            Effect::Measure(model) => {
                self.models.installs.screen = None;
                self.models.modal = None;
                self.open_model_probe_plan(model, actions);
            }
            Effect::Copy { command, notice } => {
                // `/model` closes too, so the notice shows, as Enter's copy
                // on a row leaves it.
                installs.screen = None;
                installs.copy_command = Some(command);
                self.models.modal = None;
                self.status.clear();
                self.notice(safe_text(&notice));
            }
        }
        self.send_install_requests(actions);
    }

    #[cfg(test)]
    pub(in crate::app) fn install_rows(
        &self,
        width: u16,
        height: u16,
    ) -> Option<Vec<Line<'static>>> {
        self.install_frame(width, height).map(|(rows, _)| rows)
    }

    /// The install screen's rows and whether they include a full privacy notice.
    pub(in crate::app) fn install_frame(
        &self,
        width: u16,
        height: u16,
    ) -> Option<(Vec<Line<'static>>, bool)> {
        if let Some(preparation) = &self.models.preparing {
            return Some((preparation.rows(width, &self.keymap), false));
        }
        let installs = &self.models.installs;
        let screen = installs.screen.as_ref()?;
        if let Some(transfer) = &screen.transfer {
            return Some(transfer.rows(&screen.row.id, width, height));
        }
        Some((
            screen.rows(
                width,
                height,
                installs.away.as_deref(),
                &self.keymap,
                self.install_result(),
            ),
            false,
        ))
    }

    /// Report a background job that we saw running or whose install
    /// command this terminal sent, even if the first reply is its result.
    pub(in crate::app) fn model_jobs_update(&mut self, mut update: ModelJobsUpdate) {
        if self.remote_model_host() {
            remote_job_update(&mut update);
        }
        if let ModelJobsUpdate::InstallJob(command, job) = &update
            && let Some(download) = self
                .settings
                .as_mut()
                .and_then(|settings| settings.downloading.get_mut(job.model.as_str()))
            && matches!(download, SettingsDownload::Request(id) if *id == *command)
        {
            *download = SettingsDownload::Job(job.id);
        }
        let installs = &mut self.models.installs;
        let was_installed = installs.installed_result().is_some();
        let mut before: Vec<_> = installs
            .jobs
            .iter()
            .filter(|job| running(job.phase))
            .map(|job| job.id)
            .collect();
        let mut notice_only = None;
        if let ModelJobsUpdate::InstallJob(command, job) = &update
            && job.phase.is_finished()
            && installs
                .waiting
                .iter()
                .any(|request| request.command_id == *command)
        {
            match installs.early_results.remove(&job.id) {
                Some(EarlyResult::Announced) => {}
                Some(EarlyResult::Refreshed) => notice_only = Some((**job).clone()),
                None => before.push(job.id),
            }
        }
        // A short install from another terminal can finish between two
        // polls. Refresh the open picker even if we never saw it running,
        // without announcing a historical job as a new completion.
        // A pending /model install also needs a fresh catalog, even if
        // its first read started before the install finished.
        let needs_catalog = self.models.modal.is_some()
            || self.settings.is_some()
            || installs.pending_open.is_some();
        let newly_installed = needs_catalog
            && matches!(&update, ModelJobsUpdate::Jobs(jobs) if jobs.iter().any(|job| {
                job.phase == ModelJobPhase::Installed
                    && !installs.jobs.iter().any(|old| old.id == job.id && old.phase == job.phase)
            }));
        // The screen's job ends on the screen, or with its own status.
        let followed = installs
            .screen
            .as_ref()
            .and_then(|screen| screen.job.as_ref())
            .map(|job| job.id);
        let said = installs.update(update);
        installs.clear_stale_status(&mut self.status);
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
        let early = &mut installs.early_results;
        if installs.waiting.is_empty()
            && !installs
                .screen
                .as_ref()
                .is_some_and(|screen| screen.request.is_some())
        {
            early.clear();
        } else {
            early.retain(|id, _| {
                installs
                    .jobs
                    .iter()
                    .any(|job| job.id == *id && job.phase.is_finished())
            });
            for job in &installs.jobs {
                if before.contains(&job.id) && job.phase.is_finished() {
                    early.insert(job.id, EarlyResult::Announced);
                } else if newly_installed && job.phase == ModelJobPhase::Installed {
                    early.entry(job.id).or_insert(EarlyResult::Refreshed);
                }
            }
        }
        // A service may answer Install with the finished job directly,
        // including for /model install ID with no panel underneath.
        let installed = !was_installed && installs.installed_result().is_some();
        // A pruned job may have installed the model. Check both inventories
        // once, including for /model install with no panel underneath.
        let missing = followed.is_some()
            && installs
                .screen
                .as_ref()
                .is_some_and(|screen| screen.view == View::Missing);
        if installed || newly_installed || missing || (gone || !ended.is_empty()) && needs_catalog {
            self.refresh_model_catalog();
        }
        if (installed
            || newly_installed
            || missing
            || ended
                .iter()
                .any(|job| job.phase == ModelJobPhase::Installed))
            && let Some(session) = &self.session
        {
            self.models
                .installs
                .queue(Action::ReadChatModels(session.id));
        }
        let notices: Vec<String> = ended
            .iter()
            .chain(notice_only.as_ref())
            .filter(|job| Some(job.id) != followed && Some(job.id) != shown)
            .filter_map(|job| {
                if self.remote_model_host() {
                    remote_ended_notice(job)
                } else {
                    ended_notice(job, &self.download_command(&job.model))
                }
            })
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
        self.refresh_settings_download();
    }

    /// Say how something the user started ended, as a transcript notice,
    /// which wraps at words and stays; it shows above `/model` too, whose
    /// row says the same.
    fn install_notice(&mut self, notice: &str) {
        self.notice(safe_text(notice));
    }

    /// Show the jobs in `/model`'s list.
    pub(super) fn refresh_panel_installs(&mut self) {
        let view = self.models.installs.panel_view(self.remote_model_host());
        if let Some(modal) = &mut self.models.modal {
            modal.installs = view;
        }
    }

    /// The worker can free a slot without sending us an update. Keep the
    /// normal work tick while anything is waiting, even after Esc.
    pub(in crate::app) fn install_requests_pending(&self) -> bool {
        let installs = &self.models.installs;
        installs.copy_command.is_some()
            || !installs.outbox.is_empty()
            || installs.fast != installs.watching()
    }

    /// Keep each command intact until the worker can take it. A change of
    /// polling speed follows the commands and can disappear if the progress
    /// screen closes first. Return whether a failure needs a frame.
    pub(in crate::app) fn send_install_requests(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if !self.models.installs.asked && self.session.is_some() {
            self.check_model_jobs();
        }
        if let Some(text) = self.models.installs.copy_command.take() {
            self.copy_text(text, Some(CopySource::Command), actions);
        }
        while self.install_requests_pending() {
            let slot = match actions.try_reserve() {
                Ok(slot) => slot,
                Err(mpsc::error::TrySendError::Full(_)) => return false,
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    let installs = &mut self.models.installs;
                    installs.outbox.clear();
                    installs.waiting.clear();
                    installs.pending_stops.clear();
                    installs.pending_resumes.clear();
                    if installs.watching() {
                        installs.screen = None;
                    }
                    installs.fast = false;
                    self.refresh_panel_installs();
                    let message =
                        "Quip could not send model requests. Reopen Quip and check /model.";
                    self.status = message.into();
                    self.install_notice(message);
                    return true;
                }
            };
            match self.models.installs.outbox.pop_front() {
                Some(action) => slot.send(action),
                None => {
                    let installs = &mut self.models.installs;
                    installs.fast = installs.watching();
                    slot.send(Action::ModelJobs(ModelJobs::Watch(installs.fast)));
                }
            }
        }
        false
    }

    /// Read the jobs again, as when `/model` opens.
    pub(super) fn check_model_jobs(&mut self) {
        if self.paths.is_some() {
            self.models.installs.asked = true;
            self.models
                .installs
                .queue(Action::ModelJobs(ModelJobs::Check));
        }
    }

    /// The footer's `models` segment while a job runs.
    pub(in crate::app) fn model_jobs_footer(&self) -> Option<String> {
        self.models.installs.footer()
    }
}

/// Remote job messages can include file paths and terminal commands. Build
/// descriptions from the structured progress, without using either locally.
fn remote_job_update(update: &mut ModelJobsUpdate) {
    fn redact(job: &mut ModelJob) {
        job.destination = None;
        job.next_step = None;
        let model = safe_text(&job.model);
        job.message = match job.phase {
            ModelJobPhase::Installed => format!("{model} is installed on the remote host."),
            ModelJobPhase::Cancelled => format!("Stopped installing {model} on the remote host."),
            ModelJobPhase::Failed
                if job
                    .failure
                    .as_ref()
                    .is_some_and(|f| f.kind == ModelFailureKind::DiskSpace) =>
            {
                format!("Not enough space for {model} on the remote host.")
            }
            ModelJobPhase::Failed | ModelJobPhase::NeedsTerminal => format!(
                "The install of {model} stopped. Check `quip model jobs` on the remote host."
            ),
            _ => format!("{model} is {} on the remote host.", job.short_state()),
        };
    }
    match update {
        ModelJobsUpdate::Jobs(jobs) => jobs.iter_mut().for_each(redact),
        ModelJobsUpdate::Job(job) | ModelJobsUpdate::InstallJob(_, job) => redact(job),
        ModelJobsUpdate::Older { state, .. } => *state = "Update Quip on the remote host.".into(),
        ModelJobsUpdate::InstallFailed { reason, .. } => {
            *reason =
                "Remote install could not be confirmed. Check /model on the remote host.".into()
        }
        ModelJobsUpdate::ResumeFailed { reason, .. } => {
            *reason = "Could not confirm that the remote install resumed. Check /model.".into()
        }
        ModelJobsUpdate::CancelFailed { reason, .. } => {
            *reason = "Could not confirm that the remote install stopped. Check /model.".into()
        }
        ModelJobsUpdate::Away(Some(message)) => {
            *message = "Reconnecting to the remote Quip service…".into();
        }
        ModelJobsUpdate::Away(None) => {}
    }
}

/// Job messages and next steps can name paths and commands on the host.
/// A connected client should not direct the user to run them locally.
fn remote_ended_notice(job: &ModelJob) -> Option<String> {
    let model = &job.model;
    Some(match job.phase {
        ModelJobPhase::Installed => format!("{model} is installed on the remote host."),
        ModelJobPhase::Failed | ModelJobPhase::NeedsTerminal | ModelJobPhase::Cancelled => {
            format!("The install of {model} stopped. Check `quip model jobs` on the remote host.")
        }
        _ => return None,
    })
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
    pub(super) fn remote_install_detail(&self) -> String {
        if let Some(job) = &self.job {
            return format!(
                "{} is {} on the remote host.",
                self.id,
                Self::job_state(job)
            );
        }
        if self.shown_failure().is_some() {
            return self.remote_detail();
        }
        if self.state == CatalogModelState::Unverified {
            return format!("The remote Quip service will verify {}.", self.name);
        }
        format!(
            "The remote Quip service downloads {} ({}) from Hugging Face and verifies it on the host.",
            self.name, self.size
        )
    }

    /// Advice for a model the connected daemon does not serve. The host
    /// catalog carries no paths or commands for the client to use.
    pub(super) fn remote_detail(&self) -> String {
        use CatalogModelState as State;
        let id = &self.id;
        if let Some(job) = &self.job {
            return format!(
                "{id} is {}. Check `quip model jobs` on the remote host.",
                Self::job_state(job)
            );
        }
        if self.shown_failure().is_some() {
            return format!(
                "The install of {id} stopped. Check `quip model jobs` on the remote host."
            );
        }
        match (&self.state, &self.switch) {
            (_, ModelSwitch::UnreadableSettings { .. }) => {
                "Run `quip doctor` on the remote host to check its settings.".into()
            }
            (State::Installed, ModelSwitch::Setup) | (State::EarlierInstall, _) => {
                format!("Run `quip setup` on the remote host to configure {id}.")
            }
            (State::Installed, _) => self.prepare_detail(true),
            (_, ModelSwitch::Setup) => {
                format!("Run `quip setup` on the remote host to download and configure {id}.")
            }
            _ => format!("Open Quip on the remote host and use /model to install or verify {id}."),
        }
    }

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
            ModelSwitch::Settings => "Then choose it in /settings on the Model row. Saving \
                restarts the Quip service."
                .into(),
            ModelSwitch::SettingsNextTurn => "Once listed, choose it in /model for this chat or \
                in /settings to change the default. Chats with their own model keep it."
                .into(),
            ModelSwitch::UnreadableSettings { .. } => return self.detail(),
        };
        format!("{install} {then}")
    }
}
