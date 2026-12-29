//! The `/probe` modal: the plan of a hardware capacity probe, its live
//! progress and its result, drawn with the settings dialog's select list,
//! hints and checkboxes and the tree's loader row, so keys and theming
//! match the reference agent's dialogs. Every request goes to the daemon over the runtime
//! client: the daemon owns the engine and runs the probe.
//!
//! Escape hides a running probe's modal. The footer keeps its progress
//! until it ends. Once per daemon generation, a managed engine running at
//! its conservative unmeasured context shows a banner offering `/probe`
//! until it is dismissed (`auto_probe = "prompt"` and
//! `"idle"`, which also says the daemon measures it when idle and then
//! reports the outcome of an automatic run that daemon ended; `"off"` shows
//! none). Dismissing the offer or an outcome holds in later terminals too.
//! The engine's capacity health shows in the same place first: a ceiling
//! held lower after capacity errors, a load kept partly on the CPU, and,
//! unless `auto_probe = "off"`, a measurement repeated spills made suspect.

use super::{
    listing::wrap,
    models::grouped,
    settings::{CHECKED, UNCHECKED, checkbox, hint, push_choices, push_text},
    tree::summary::progress_row,
};
use crate::keymap::{Action::*, Keymap};
use crate::{
    PROBE_QUIET_SECONDS as QUIET_SECONDS,
    palette::role,
    probe_eta_text,
    settings::InstancesCheck,
    transcript::{safe_text, text_lines, text_rows},
};
use crossterm::event::{KeyCode, KeyEvent};
use quip_types::{
    AutoProbe, CapacityCommand, CapacityPhase, CapacityPrefill, CapacityProbeRequest,
    CapacityProgress, CapacityRun, CapacityScope, CapacityStart, CapacityStatus, CapacitySummary,
    CapacityTrigger, EngineBackend, MemoryMode,
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::path::{Path, PathBuf};
use std::time::Duration;

const TITLE: &str = "Hardware probe";
const USAGE: &str = "Usage: /probe [context|instances|dry-run|status|cancel]";
const RUN_CHANGED: &str = "The probe changed. Review /probe status before cancelling.";
/// The plan's note when `/probe instances` cannot decide as `quip probe
/// --instances-only` does.
const INSTANCES_NOTE: &str = "This terminal cannot check the instance count by itself: Start \
                              probe runs a full probe, which also measures the context. `quip \
                              probe --instances-only` checks the count without a probe.";
/// The file that remembers the daemon generations whose offer and the
/// automatic runs whose outcome were dismissed, one per line, so a later
/// terminal does not show them again.
const BANNER_FILE: &str = "probe-banner-dismissed";
/// The dismissals the file keeps, newest last.
const BANNER_FILE_KEYS: usize = 16;

/// What a key in the modal asks the app to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Effect {
    Stay,
    /// Close the modal.
    Close,
    /// Hide the modal while the probe runs; the footer keeps its progress.
    Hide,
    Send(CapacityCommand),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Plan,
    Progress,
    Result,
}

/// The plan's select list, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    Start,
    RequestBoundary,
    IncludeOffload,
    Cancel,
}

pub(super) struct Modal {
    view: View,
    selected: usize,
    scope: CapacityScope,
    dry_run: bool,
    request_boundary: bool,
    include_offload: bool,
    /// Only a plan opened for a particular model binds Start to that ID.
    expected_model: Option<String>,
    /// Why the plan opened, shown above its choices.
    note: Option<&'static str>,
}

/// What the app shows of a capacity answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Said {
    /// A result or a refusal of a request the user made, for the
    /// transcript.
    Notice(String),
    /// A background read the daemon refused, for the status line once.
    Status(String),
}

/// The chat open in this terminal, for the chats a probe compacts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct OpenChat<'a> {
    pub(super) name: &'a str,
    /// The context its last request used.
    pub(super) used: u64,
    /// Its own context ceiling, when it chose one.
    pub(super) ceiling: Option<u64>,
}

/// What the app knows of capacity, the modal, the footer segment and the
/// banner.
#[derive(Default)]
pub(super) struct Probe {
    /// The daemon's latest capacity status.
    pub(super) status: Option<CapacityStatus>,
    /// Last typed model-pool read, independent of the dismissible banner.
    pub(super) pool: Option<quip_types::PoolStatus>,
    /// Local monotonic time of the last successful status poll.
    received: Duration,
    /// The daemon generation that answered it.
    generation: Option<String>,
    pub(super) modal: Option<Modal>,
    /// The run this terminal started or watched, so its end is seen once.
    followed: Option<String>,
    /// Background polls may follow another run. Only reopening the
    /// probe can transfer cancellation to that replacement.
    cancel_target: Option<String>,
    /// Requests for the network worker, sent after an update.
    pub(super) requests: Vec<CapacityCommand>,
    /// The first status was asked for, for the banner.
    pub(super) asked: bool,
    /// A run applied a new ceiling: the open chat's limits are read again.
    pub(super) refetch: bool,
    /// The banner's text while it shows.
    pub(super) banner: Option<String>,
    /// What dismissing the banner remembers.
    banner_key: Option<BannerKey>,
    /// A background status read is wanted: for the banner once a chat is
    /// open, after a settings save, and when `/model` opens.
    pub(super) check: bool,
    /// The worker can free queue space without sending an update.
    pub(super) retry_reads: bool,
    /// The last refusal of a background read, said once.
    background_error: Option<String>,
    /// Banners this terminal or, for offers and automatic outcomes, an
    /// earlier one dismissed, by [`BannerKey::key`].
    dismissed: Vec<String>,
    /// Where dismissed offers and outcomes are remembered, when the
    /// terminal has a state directory.
    banner_file: Option<PathBuf>,
}

/// What dismissing the banner remembers.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BannerKey {
    /// The unmeasured host's offer, by daemon generation.
    Offer(String),
    /// An automatic run's outcome, by run ID.
    Outcome(String),
    /// A capacity health notice, by daemon generation and text. Each
    /// terminal says it again.
    Health(String),
}

impl BannerKey {
    fn key(&self) -> &str {
        match self {
            Self::Offer(key) | Self::Outcome(key) | Self::Health(key) => key,
        }
    }
}

/// The dismissals in the banner file at `path`, oldest first.
fn read_dismissed(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

impl Probe {
    pub(super) fn new(state: Option<&Path>) -> Self {
        let banner_file = state.map(|state| state.join(BANNER_FILE));
        let dismissed = banner_file
            .as_deref()
            .map(read_dismissed)
            .unwrap_or_default();
        Self {
            banner_file,
            dismissed,
            ..Self::default()
        }
    }

    /// The running probe, if the daemon reports one.
    pub(super) fn running(&self) -> Option<&CapacityRun> {
        self.status
            .as_ref()?
            .run
            .as_ref()
            .filter(|run| !run.phase.is_finished())
    }

    /// A failed request must not count as reviewing a replacement.
    pub(super) fn review_run(&mut self) {
        self.cancel_target = self.running().map(|run| run.run_id.clone());
    }

    pub(super) fn reviewed_run_active(&self) -> bool {
        self.running()
            .is_some_and(|run| self.cancel_target.as_ref() == Some(&run.run_id))
    }

    /// Includes the wait for the first status after starting a probe.
    pub(super) fn showing_progress(&self) -> bool {
        self.modal
            .as_ref()
            .is_some_and(|modal| modal.view == View::Progress)
    }

    /// A percentage describes one prompt. A run may try several sizes.
    pub(super) fn footer(&self, now: Duration) -> Option<String> {
        let run = self.running()?;
        let age = now.saturating_sub(self.received).as_secs();
        if age >= QUIET_SECONDS {
            return Some(format!(
                "probe · waiting for update · {} elapsed",
                elapsed(run, age)
            ));
        }
        if run.phase != CapacityPhase::Measuring {
            return Some(format!("probe {}", phase_label(run.phase)));
        }
        let progress = run.progress.as_ref();
        let mut text = "probe".to_owned();
        if let Some(eta) = progress.and_then(|p| probe_eta_text(p, age)) {
            text.push_str(&format!(" {eta} ·"));
        }
        let Some((input, percent)) = progress.and_then(prompt) else {
            return Some(format!("{text} {} elapsed", elapsed(run, age)));
        };
        if input.processed == input.total {
            return Some("probe checking reply".into());
        }
        text.push_str(&format!(" prompt {percent}%"));
        let quiet = input.last_update_seconds.saturating_add(age);
        if quiet >= QUIET_SECONDS {
            text.push_str(&format!(" · last update {} ago", clock(quiet)));
        } else if let Some(eta) = eta_left(progress, age) {
            text.push_str(&format!(" · ETA {}", clock(eta)));
        }
        Some(text)
    }

    /// Which model the daemon would measure, if it confirmed one.
    pub(super) fn model(&self) -> Option<&str> {
        self.status.as_ref()?.probe_model.as_deref()
    }

    /// The memory mode production runs, when the daemon says.
    pub(super) fn memory(&self) -> Option<MemoryMode> {
        self.status.as_ref()?.current.as_ref()?.memory_mode()
    }

    /// `/probe` and its subcommands, which map to `quip probe`'s flags.
    /// Returns the status line to show, if any.
    pub(super) fn command(&mut self, argument: &str) -> Option<String> {
        let start = |scope, dry_run| {
            CapacityCommand::Start(CapacityProbeRequest {
                scope,
                start: CapacityStart::TurnBoundary,
                dry_run,
                wait_seconds: None,
                include_offload: false,
                trigger: CapacityTrigger::Explicit,
                allow_partial_offload: false,
                full_context: false,
            })
        };
        let (command, view) = match argument {
            "" => (CapacityCommand::Status, View::Plan),
            "context" | "--context-only" => {
                (start(CapacityScope::ContextOnly, false), View::Progress)
            }
            // The app asks the host for `quip probe --instances-only`'s
            // decision first; without one, the plan says what Start runs.
            "instances" | "--instances-only" => return self.instances(None).err(),
            "dry-run" | "--dry-run" => (start(CapacityScope::Full, true), View::Progress),
            "status" | "--status" => (CapacityCommand::Status, View::Progress),
            "cancel" | "--cancel" => {
                let Some(run) = self.running() else {
                    return Some("No active probe shown. Check /probe status first.".into());
                };
                if !self.reviewed_run_active() {
                    return Some(RUN_CHANGED.into());
                }
                let run_id = run.run_id.clone();
                self.requests
                    .push(CapacityCommand::CancelObserved { run_id });
                return None;
            }
            _ => return Some(USAGE.into()),
        };
        self.open(view, command, None);
        None
    }

    fn open(&mut self, view: View, command: CapacityCommand, note: Option<&'static str>) {
        self.dismiss_banner();
        let mut modal = Modal::new(view, self.status.as_ref());
        modal.note = note;
        self.modal = Some(modal);
        self.requests.push(command);
    }

    /// The plan, as `/probe` opens it, for the re-probe actions of
    /// `/settings` and `/model`: nothing starts before Enter.
    pub(super) fn plan(&mut self) {
        self.command("");
    }

    pub(super) fn model_plan(&mut self, model: String) {
        self.plan();
        if let Some(modal) = &mut self.modal {
            modal.expected_model = Some(model);
        }
    }

    /// `/probe instances` once `check`, `quip probe --instances-only`'s
    /// decision, says whether a full probe must measure a new automatic
    /// count. Without a decision the plan opens with a note, and Enter runs
    /// a full probe. Returns what to tell the user, or why nothing can run.
    pub(super) fn instances(
        &mut self,
        check: Option<Result<InstancesCheck, String>>,
    ) -> Result<Option<String>, String> {
        match check {
            Some(Ok(check)) => {
                if check.probe {
                    self.open(
                        View::Progress,
                        CapacityCommand::Start(CapacityProbeRequest {
                            scope: CapacityScope::Full,
                            start: CapacityStart::TurnBoundary,
                            dry_run: false,
                            wait_seconds: None,
                            include_offload: false,
                            trigger: CapacityTrigger::Explicit,
                            allow_partial_offload: false,
                            full_context: false,
                        }),
                        None,
                    );
                }
                Ok(Some(check.message))
            }
            Some(Err(error)) => Err(error),
            None => {
                self.open(View::Plan, CapacityCommand::Status, Some(INSTANCES_NOTE));
                Ok(None)
            }
        }
    }

    /// A capacity status or refusal from the daemon, for a request the user
    /// made or, unless `requested`, a background read.
    pub(super) fn update(
        &mut self,
        status: Result<Box<CapacityStatus>, String>,
        generation: Option<String>,
        requested: bool,
        now: Duration,
    ) -> Option<Said> {
        // Never retarget a picker plan when a newer status arrives.
        // The daemon checks again at Start in case it changed since then.
        if status.is_err()
            && let Some(previous) = &mut self.status
        {
            previous.probe_model = None;
        }
        // Two runs can follow one another between frames, even on the
        // same model. Don't transfer the old screen's cancel key.
        let changed_run = matches!(
            (&self.modal, &self.cancel_target, &status),
            (Some(_), Some(id), Ok(next)) if next.run.as_ref().is_none_or(|run| &run.run_id != id)
        );
        let invalid_plan = self.modal.as_ref().is_some_and(|modal| {
            // A replacement daemon can already be probing a different model.
            // Never show that run's progress or controls under the old plan.
            let Some(model) = &modal.expected_model else {
                return false;
            };
            let Ok(next) = &status else { return true };
            changed_run || next.probe_model.as_ref() != Some(model)
        });
        if invalid_plan || changed_run {
            self.modal = None;
        }
        let status = match status {
            Ok(status) => *status,
            Err(error) if requested => {
                // A refused start leaves the plan open with the reason.
                let running = self.running().is_some();
                if let Some(modal) = &mut self.modal
                    && modal.view == View::Progress
                    && !running
                {
                    modal.view = View::Plan;
                }
                return Some(Said::Notice(error));
            }
            // A daemon that keeps refusing a background read, such as one
            // from before capacity requests, is said once.
            Err(error) => {
                if self.background_error.as_ref() == Some(&error) {
                    return None;
                }
                self.background_error = Some(error.clone());
                return Some(Said::Status(error));
            }
        };
        self.background_error = None;
        if generation.is_some() {
            self.generation = generation;
        }
        let mut notice = None;
        // A new daemon can have no final record for the previous run.
        let followed = self.followed.take();
        if let Some(run) = &status.run {
            if !run.phase.is_finished() {
                self.cancel_target.get_or_insert_with(|| run.run_id.clone());
                self.followed = Some(run.run_id.clone());
            } else if followed.as_deref() == Some(run.run_id.as_str()) {
                if run.phase == CapacityPhase::Applied {
                    self.refetch = true;
                }
                notice = Some(result_title(run));
                if let Some(modal) = &mut self.modal
                    && modal.view == View::Progress
                {
                    modal.view = View::Result;
                    modal.selected = 0;
                }
            }
        }
        if let Some(modal) = &mut self.modal
            && modal.view == View::Plan
            && status
                .run
                .as_ref()
                .is_some_and(|run| !run.phase.is_finished())
        {
            modal.view = View::Progress;
        }
        if let Some(modal) = &mut self.modal
            && modal.view == View::Progress
            && status
                .run
                .as_ref()
                .is_none_or(|run| run.phase.is_finished())
            && notice.is_none()
        {
            // `/probe status` with nothing running shows the last result.
            modal.view = if status.run.is_some() {
                View::Result
            } else {
                View::Plan
            };
        }
        if let Some(modal) = &mut self.modal
            && (self.status.as_ref().and_then(|s| s.probe_model.as_ref())
                != status.probe_model.as_ref()
                || !modal.can_compare_offload(Some(&status)))
        {
            modal.include_offload = false;
        }
        self.received = now;
        self.status = Some(status);
        self.refresh_banner();
        if invalid_plan {
            return Some(Said::Notice(
                "The probe target changed. Reopen /model to review the selection.".into(),
            ));
        }
        if changed_run {
            return Some(Said::Notice(RUN_CHANGED.into()));
        }
        notice.filter(|_| self.modal.is_none()).map(Said::Notice)
    }

    /// Only the concurrency notice changed. Keep probe progress, the
    /// dismissal history and any independent token cap.
    pub(super) fn pool_notice(&mut self, notice: Option<String>) {
        if let Some(status) = &mut self.status {
            let health = status.health.get_or_insert_with(Default::default);
            health.pool_notice = notice;
            if *health == quip_types::CapacityHealth::default() {
                status.health = None;
            }
            self.refresh_banner();
        }
    }

    fn refresh_banner(&mut self) {
        self.banner = None;
        self.banner_key = None;
        let (Some(status), Some(generation)) = (&self.status, &self.generation) else {
            return;
        };
        if self.running().is_some() {
            return;
        }
        let Some(current) = status.current.as_ref() else {
            return;
        };
        let notifies = status.auto_probe.notifies();
        // Health is about the engine as it runs now, so it shows first; a
        // suspect measurement's re-probe suggestion follows auto_probe.
        let health = status.health.clone().unwrap_or_default();
        let notices = [
            health.cap_notice,
            health.pool_notice,
            health.degraded,
            health.pipeline_off,
            health.suspect.filter(|_| notifies),
        ];
        // /probe measures the probe target. For a different model point
        // to the chat setting that can actually change its ceiling.
        let others = status.other_health.iter().filter_map(|(model, health)| {
            let limit = health.cap_tokens?;
            Some(format!("{model} is held to {} tokens after capacity errors. Choose a lower ceiling in /model.", grouped(limit)))
        });
        if let Some(notice) = notices
            .into_iter()
            .flatten()
            .chain(others)
            .find(|notice| !self.dismissed.contains(&format!("{generation} {notice}")))
        {
            self.banner_key = Some(BannerKey::Health(format!("{generation} {notice}")));
            self.banner = Some(notice);
            return;
        }
        if !notifies {
            return;
        }
        // The outcome of a probe this daemon ran by itself, until dismissed
        // in any terminal. A run the daemon ended carries the limits from
        // before it; one read back from the run record after a restart does
        // not, and an earlier daemon's outcome gives way to the offer below,
        // since the host may have changed since.
        if let Some(run) = status
            .run
            .as_ref()
            .filter(|run| run.automatic && run.phase.is_finished() && run.before.is_some())
        {
            if !self.dismissed.contains(&run.run_id) {
                self.banner_key = Some(BannerKey::Outcome(run.run_id.clone()));
                self.banner = Some(automatic_outcome(run));
            }
            return;
        }
        let managed = matches!(
            status.backend,
            EngineBackend::Omlx | EngineBackend::LlamaCpp
        );
        if self.dismissed.contains(generation)
            || !managed
            || !current.automatic
            || current.measured_at.is_some()
        {
            return;
        }
        // One row at 120 columns and two at 80; `/probe` opens the plan,
        // which says how long the probe may take and what it interrupts.
        let measure = if status.auto_probe == AutoProbe::Idle {
            "Daemon probes after 10 idle min; /probe now"
        } else {
            "/probe measures it"
        };
        self.banner_key = Some(BannerKey::Offer(generation.clone()));
        let estimate = match status.backend {
            EngineBackend::LlamaCpp if current.gpus.len() > 1 => "about 5 min",
            EngineBackend::LlamaCpp => "about 2 min",
            _ => "about 8 min",
        };
        let tokens = grouped(current.context_tokens);
        self.banner = Some(match provisional(current) {
            Some((_, measured_on)) => format!(
                "Provisional {tokens}-token context from {measured_on}. {measure} ({estimate})."
            ),
            None => format!(
                "Capacity not measured: conservative {tokens}-token context. {measure} ({estimate})."
            ),
        });
    }

    /// Hide the banner here, and an offer or an automatic outcome in later
    /// terminals too.
    pub(super) fn dismiss_banner(&mut self) {
        self.banner = None;
        let Some(banner) = self.banner_key.take() else {
            return;
        };
        let key = banner.key().to_owned();
        if !self.dismissed.contains(&key) {
            self.dismissed.push(key.clone());
        }
        // Health is said again in each terminal.
        if matches!(banner, BannerKey::Health(_)) {
            return;
        }
        let Some(path) = &self.banner_file else {
            return;
        };
        // Another terminal may have added its own since this one started.
        let mut kept = read_dismissed(path);
        kept.retain(|line| *line != key);
        kept.push(key);
        let excess = kept.len().saturating_sub(BANNER_FILE_KEYS);
        let text: String = kept[excess..]
            .iter()
            .map(|key| format!("{key}\n"))
            .collect();
        let _ = std::fs::write(path, text);
    }

    /// A key while the modal shows.
    pub(super) fn key(&mut self, key: KeyEvent, keys: &Keymap) -> Effect {
        let running = self
            .status
            .as_ref()
            .and_then(|s| s.run.as_ref())
            .filter(|run| !run.phase.is_finished());
        let Some(modal) = &mut self.modal else {
            return Effect::Stay;
        };
        let effect = modal.key(key, self.status.as_ref(), running, keys);
        match &effect {
            Effect::Close => self.modal = None,
            Effect::Hide => self.modal = None,
            Effect::Send(CapacityCommand::Start(_) | CapacityCommand::ProbeModel { .. }) => {
                if let Some(modal) = &mut self.modal {
                    modal.view = View::Progress;
                }
            }
            _ => {}
        }
        effect
    }

    /// The modal's rows, with the chat that is open and how much context
    /// its last request used, for the chats that will compact.
    pub(super) fn rows(
        &self,
        width: u16,
        height: u16,
        spinner: char,
        open_chat: Option<OpenChat<'_>>,
        keys: &Keymap,
        now: Duration,
    ) -> Option<Vec<Line<'static>>> {
        let modal = self.modal.as_ref()?;
        Some(modal.rows(
            self.status.as_ref(),
            (width, height),
            now.saturating_sub(self.received).as_secs(),
            spinner,
            open_chat,
            keys,
        ))
    }
}

impl Modal {
    fn new(view: View, status: Option<&CapacityStatus>) -> Self {
        let running = status
            .and_then(|status| status.run.as_ref())
            .is_some_and(|run| !run.phase.is_finished());
        Self {
            view: if running { View::Progress } else { view },
            selected: 0,
            scope: CapacityScope::Full,
            dry_run: false,
            request_boundary: false,
            include_offload: false,
            expected_model: None,
            note: None,
        }
    }

    fn can_compare_offload(&self, status: Option<&CapacityStatus>) -> bool {
        status.is_some_and(|s| {
            s.backend == EngineBackend::Omlx
                // Older daemons omit the probe model and only serve Qwen4.
                && matches!(
                    self.expected_model.as_deref().or(s.probe_model.as_deref()),
                    None | Some("qwen4-abliterated" | "qwen4-standard")
                )
        })
    }

    fn choices(&self, status: Option<&CapacityStatus>) -> Vec<Choice> {
        let mut choices = vec![Choice::Start, Choice::RequestBoundary];
        if self.can_compare_offload(status) {
            choices.push(Choice::IncludeOffload);
        }
        choices.push(Choice::Cancel);
        choices
    }

    fn request(&self, status: Option<&CapacityStatus>) -> CapacityCommand {
        let request = CapacityProbeRequest {
            scope: self.scope,
            start: if self.request_boundary {
                CapacityStart::RequestBoundary
            } else {
                CapacityStart::TurnBoundary
            },
            dry_run: self.dry_run,
            wait_seconds: None,
            include_offload: self.include_offload && self.can_compare_offload(status),
            trigger: CapacityTrigger::Explicit,
            allow_partial_offload: false,
            full_context: false,
        };
        match &self.expected_model {
            Some(model) => CapacityCommand::ProbeModel {
                model: model.clone(),
                request,
            },
            None => CapacityCommand::Start(request),
        }
    }

    fn key(
        &mut self,
        key: KeyEvent,
        status: Option<&CapacityStatus>,
        running: Option<&CapacityRun>,
        keys: &Keymap,
    ) -> Effect {
        let plain = key.modifiers.is_empty();
        let action = keys.selection_with_letters(&key);
        let cancel = action == Some(TuiSelectCancel);
        match self.view {
            View::Plan => {
                if cancel {
                    return Effect::Close;
                }
                let choices = self.choices(status);
                let enter = action == Some(TuiSelectConfirm);
                match action {
                    Some(TuiSelectUp) => self.selected = self.selected.saturating_sub(1),
                    Some(TuiSelectDown) => {
                        self.selected = (self.selected + 1).min(choices.len() - 1)
                    }
                    Some(TuiSelectPageUp) => self.selected = 0,
                    Some(TuiSelectPageDown) => self.selected = choices.len() - 1,
                    None if plain && key.code == KeyCode::Char('r') => {
                        self.request_boundary = !self.request_boundary
                    }
                    _ if enter || (plain && key.code == KeyCode::Char(' ')) => {
                        match choices[self.selected.min(choices.len() - 1)] {
                            Choice::Start if enter => return Effect::Send(self.request(status)),
                            Choice::Cancel if enter => return Effect::Close,
                            Choice::RequestBoundary => {
                                self.request_boundary = !self.request_boundary;
                            }
                            Choice::IncludeOffload => {
                                self.include_offload = !self.include_offload;
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
                Effect::Stay
            }
            View::Progress => match key.code {
                _ if cancel => Effect::Hide,
                KeyCode::Char('c') if plain => match (running, &self.expected_model) {
                    (Some(run), Some(model)) => Effect::Send(CapacityCommand::CancelRun {
                        model: model.clone(),
                        run_id: run.run_id.clone(),
                    }),
                    (Some(run), None) => Effect::Send(CapacityCommand::CancelObserved {
                        run_id: run.run_id.clone(),
                    }),
                    (None, _) => Effect::Stay,
                },
                _ => Effect::Stay,
            },
            View::Result if cancel || action == Some(TuiSelectConfirm) => Effect::Close,
            View::Result => Effect::Stay,
        }
    }

    fn rows(
        &self,
        status: Option<&CapacityStatus>,
        (width, height): (u16, u16),
        age: u64,
        spinner: char,
        open_chat: Option<OpenChat<'_>>,
        keys: &Keymap,
    ) -> Vec<Line<'static>> {
        let accent = role("accent");
        let muted = role("muted");
        let mut rows = vec![Line::raw("")];
        let backend = status.map(|status| status.backend);
        let run = status.and_then(|status| status.run.as_ref());
        let title = match (self.view, run) {
            (View::Result, Some(run)) => result_title(run),
            _ => TITLE.into(),
        };
        push_text(
            &mut rows,
            &title,
            " ",
            width,
            accent.add_modifier(Modifier::BOLD),
        );
        rows.push(Line::raw(""));
        match self.view {
            View::Plan => {
                if let Some(note) = self.note {
                    push_text(&mut rows, note, " ", width, muted);
                }
                if let Some(model) = status.and_then(|s| s.probe_model.as_deref()) {
                    push_text(
                        &mut rows,
                        &format!("Model: {}", safe_text(model)),
                        " ",
                        width,
                        accent,
                    );
                }
                let backend = backend.unwrap_or(EngineBackend::None);
                if !matches!(backend, EngineBackend::Omlx | EngineBackend::LlamaCpp) {
                    push_text(
                        &mut rows,
                        "Only a daemon-owned inference engine can be probed; this daemon has \
                         none.",
                        " ",
                        width,
                        muted,
                    );
                } else {
                    let current = status.and_then(|status| status.current.as_ref());
                    let gpus = current.map_or(&[][..], |current| current.gpus.as_slice());
                    if backend == EngineBackend::Omlx {
                        let compare_ssd = self.include_offload
                            && self.can_compare_offload(status)
                            && current.and_then(CapacitySummary::memory_mode)
                                != Some(MemoryMode::SsdPle);
                        for line in [
                            "Checks the context size and, if automatic, how many instances fit.",
                            if compare_ssd {
                                "The SSD comparison has a 45-minute measurement limit \
                                 including retries."
                            } else {
                                "About 8 minutes. Allow up to 15 minutes, or up to 45 \
                                 when resuming a slow context search."
                            },
                            "Allow extra time for running work to finish and for model shutdown \
                             and restart.",
                        ] {
                            push_text(&mut rows, line, " ", width, muted);
                        }
                        // The daemon resolves the saved plan when it starts
                        // the probe. The status response omits that setting.
                        if self.scope == CapacityScope::Full
                            && !self.dry_run
                            && !self.include_offload
                            && current.and_then(CapacitySummary::memory_mode)
                                != Some(MemoryMode::SsdPle)
                        {
                            push_text(
                                &mut rows,
                                "With capacity.plan, allow up to 45 minutes each for capacity and concurrency instead.",
                                " ",
                                width,
                                muted,
                            );
                        }
                    } else {
                        push_text(
                            &mut rows,
                            &format!(
                                "Measures the largest context this host holds and, while the \
                                 instance count is automatic, how many instances fit. {}.",
                                linux_duration(gpus.len())
                            ),
                            " ",
                            width,
                            muted,
                        );
                    }
                    if gpus.len() > 1 {
                        push_text(
                            &mut rows,
                            &format!(
                                "On {} GPUs: {}, one copy split by layers.",
                                gpus.len(),
                                joined(gpus)
                            ),
                            " ",
                            width,
                            muted,
                        );
                    }
                    push_text(
                        &mut rows,
                        if self.request_boundary {
                            "It starts once in-flight requests finish; a running turn's next \
                             request waits for the probe, then continues. The model is stopped \
                             while it measures."
                        } else {
                            "Running turns finish first; new turns and goal continuations wait \
                             for the probe, then continue. The model is stopped while it \
                             measures."
                        },
                        " ",
                        width,
                        muted,
                    );
                }
                if let Some(current) = status.and_then(|status| status.current.as_ref()) {
                    push_text(
                        &mut rows,
                        &format!("Now: {}", summary_line(current)),
                        " ",
                        width,
                        muted,
                    );
                }
                let work = status.and_then(|status| status.work.as_ref());
                match work {
                    Some(work) if !work.is_empty() => {
                        for (label, chats) in
                            [("Running", &work.running), ("Waiting", &work.waiting)]
                        {
                            if !chats.is_empty() {
                                let names: Vec<String> =
                                    chats.iter().map(|chat| chat_name(&chat.name)).collect();
                                push_text(
                                    &mut rows,
                                    &format!("{label}: {}", names.join(", ")),
                                    " ",
                                    width,
                                    muted,
                                );
                            }
                        }
                    }
                    Some(_) => push_text(
                        &mut rows,
                        "No chat is running or waiting.",
                        " ",
                        width,
                        muted,
                    ),
                    None => {}
                }
                rows.push(Line::raw(""));
                let choices = self.choices(status);
                let options: Vec<String> = choices
                    .iter()
                    .map(|choice| match choice {
                        Choice::Start if self.dry_run => "Measure without applying".into(),
                        Choice::Start => "Start probe".into(),
                        Choice::RequestBoundary => {
                            checkbox("Start at the next request boundary", self.request_boundary)
                        }
                        Choice::IncludeOffload => {
                            checkbox("Include SSD-backed embeddings", self.include_offload)
                        }
                        Choice::Cancel => "Cancel".into(),
                    })
                    .collect();
                let selected = self.selected.min(options.len() - 1);
                let available = usize::from(height).saturating_sub(rows.len() + 4).max(1);
                push_choices(
                    &mut rows, &options, selected, width, available, accent, muted,
                );
                rows.push(Line::raw(""));
                let toggle = [CHECKED, UNCHECKED]
                    .iter()
                    .any(|marker| options[selected].starts_with(marker));
                let navigation = keys.navigation();
                let confirm = keys.text(TuiSelectConfirm);
                let toggle_key = if confirm.is_empty() {
                    "space".to_owned()
                } else {
                    format!("space/{confirm}")
                };
                let shortcuts = if toggle {
                    [
                        (navigation.as_str(), "move"),
                        (toggle_key.as_str(), "toggle"),
                        ("r", "request boundary"),
                        (keys.compact_cancel("esc"), "cancel"),
                    ]
                } else {
                    [
                        (navigation.as_str(), "navigate"),
                        (confirm, "select"),
                        ("r", "request boundary"),
                        (keys.text(TuiSelectCancel), "cancel"),
                    ]
                };
                rows.push(hint(&shortcuts, muted));
            }
            View::Progress => {
                // An older daemon may retain the preceding step during restoration.
                let progress = run
                    .filter(|run| run.phase == CapacityPhase::Measuring)
                    .and_then(|run| run.progress.as_ref());
                let detail = progress
                    .map(|progress| progress.detail.clone())
                    .filter(|detail| !detail.is_empty())
                    .or_else(|| run.map(|run| capitalized(phase_label(run.phase))))
                    .unwrap_or_else(|| "Starting the probe".into());
                let body = width.saturating_sub(4);
                for (index, row) in text_lines(&[Span::raw(detail)], body)
                    .into_iter()
                    .enumerate()
                {
                    rows.push(progress_row(
                        if index == 0 { spinner } else { ' ' },
                        "accent",
                        row.to_string(),
                    ));
                }
                if let Some(run) = run {
                    let mut timing = format!("Elapsed {}", elapsed(run, age));
                    let eta = eta_left(progress, age);
                    if age >= QUIET_SECONDS {
                        timing.push_str(&format!(
                            "\nWaiting for a daemon update · last status {} ago",
                            clock(age)
                        ));
                    } else if let Some((input, percent)) = progress.and_then(prompt) {
                        let counts = if input.processed == input.total {
                            format!(
                                "Read {} prompt tokens · checking reply",
                                grouped(input.total)
                            )
                        } else {
                            let quiet = input.last_update_seconds.saturating_add(age);
                            if quiet >= QUIET_SECONDS {
                                timing.push_str(&format!("\nNo new tokens for {}", clock(quiet)));
                            } else if let Some(eta) = eta {
                                timing.push_str(&format!(" · Prompt ETA {}", clock(eta)));
                            }
                            format!(
                                "Prompt {percent}% · {} / {} tokens",
                                grouped(input.processed),
                                grouped(input.total)
                            )
                        };
                        rows.extend(text_rows(&counts, width, muted));
                    } else if let Some(eta) = eta {
                        timing.push_str(&format!(" · Step ETA {}", clock(eta)));
                    }
                    rows.extend(text_rows(&timing, width, muted));
                    if let Some(eta) = progress.and_then(|p| probe_eta_text(p, age)) {
                        rows.extend(text_rows(&format!("Probe {eta}"), width, muted));
                    }
                    if let Some(notice) = progress.and_then(|progress| progress.notice.as_deref()) {
                        push_text(&mut rows, notice, " ", width, muted);
                    }
                }
                rows.push(Line::raw(""));
                let cancel = if run.is_some_and(|run| !run.phase.is_finished()) {
                    "c"
                } else {
                    ""
                };
                rows.push(hint(
                    &[
                        (cancel, "cancel probe"),
                        (keys.compact_cancel("esc"), "hide"),
                    ],
                    muted,
                ));
            }
            View::Result => {
                if let Some(run) = run {
                    if let Some(before) = &run.before {
                        push_text(
                            &mut rows,
                            &format!("Before: {}", summary_line(before)),
                            " ",
                            width,
                            muted,
                        );
                    }
                    if let Some(after) = &run.after {
                        push_text(
                            &mut rows,
                            &format!("After: {}", summary_line(after)),
                            " ",
                            width,
                            muted,
                        );
                    }
                    if let (Some(before), Some(after)) = (&run.before, &run.after)
                        && before.instances != after.instances
                    {
                        push_text(
                            &mut rows,
                            &format!("Instances: {} → {}", before.instances, after.instances),
                            " ",
                            width,
                            muted,
                        );
                    }
                    if let Some(detail) = &run.detail {
                        push_text(&mut rows, detail, " ", width, muted);
                    }
                    if let Some(proposal) = &run.proposal {
                        push_text(&mut rows, proposal, " ", width, muted);
                    }
                    if let Some(after) = &run.after {
                        push_text(
                            &mut rows,
                            &compacting(open_chat, after.context_tokens),
                            " ",
                            width,
                            muted,
                        );
                    }
                }
                rows.push(Line::raw(""));
                push_choices(&mut rows, &["Close".into()], 0, width, 1, accent, muted);
                rows.push(Line::raw(""));
                rows.push(hint(
                    &[
                        (keys.text(TuiSelectConfirm), "close"),
                        (keys.text(TuiSelectCancel), "close"),
                    ],
                    muted,
                ));
            }
        }
        rows.push(Line::raw(""));
        rows
    }
}

/// Whether the open chat compacts at its next turn under the new ceiling
/// `limit`: its window is its own ceiling within the limit, and it compacts
/// past that window less the agent's reserve.
fn compacting(open_chat: Option<OpenChat<'_>>, limit: u64) -> String {
    let Some(chat) = open_chat else {
        return "Chats that will compact: none open here.".into();
    };
    let window = chat.ceiling.map_or(limit, |ceiling| ceiling.min(limit));
    let trigger = compaction_trigger(window);
    if chat.used > trigger {
        format!(
            "Chats that will compact: {} ({} tokens of context, past the {}-token compaction \
             point) at its next turn.",
            chat_name(chat.name),
            grouped(chat.used),
            grouped(trigger)
        )
    } else {
        format!(
            "Chats that will compact: none open here; this chat compacts past {} tokens.",
            grouped(trigger)
        )
    }
}

/// Where a chat with a `window`-token context compacts, as the agent's
/// `CompactionPolicy::for_capacity` sets it: the window less a reserve of a
/// quarter of it, at most 65,536 tokens, and at least the output it allows,
/// an eighth of the window up to 32,768 tokens.
pub(super) fn compaction_trigger(window: u64) -> u64 {
    if window < 2 {
        return 0;
    }
    let output = 32_768.min((window / 8).max(1));
    let reserve = 65_536.min(window / 4).max(output).min(window - 1);
    window - reserve
}

/// `Hardware probe applied` and the like.
fn result_title(run: &CapacityRun) -> String {
    if run.overlap_result().is_some() {
        return "Overlap diagnostic complete".into();
    }
    format!("{TITLE} {}", phase_label(run.phase))
}

/// The banner after a probe the daemon started by itself.
fn automatic_outcome(run: &CapacityRun) -> String {
    let detail = run
        .detail
        .as_deref()
        .map(|detail| format!(": {}", safe_text(detail.trim_end_matches('.'))))
        .unwrap_or_default();
    match (run.phase, run.after.as_ref()) {
        (CapacityPhase::Applied, Some(after)) => format!(
            "The daemon measured this host's capacity while it was idle: chats now use up to {} \
             tokens.",
            grouped(after.context_tokens)
        ),
        (CapacityPhase::Deferred, _) => format!(
            "The daemon's automatic capacity probe was deferred{detail}. It tries again after a \
             day; /probe measures it now."
        ),
        (phase, _) => format!(
            "The daemon's automatic capacity probe {}{detail}. /probe measures it now.",
            phase_label(phase)
        ),
    }
}

/// The daemon supplies the run age even for a late follower. Advance
/// between polls on the terminal's monotonic clock.
fn elapsed(run: &CapacityRun, age: u64) -> String {
    clock((run.updated_at.saturating_sub(run.started_at) / 1_000).saturating_add(age))
}

fn eta_left(progress: Option<&CapacityProgress>, age: u64) -> Option<u64> {
    progress?
        .eta_seconds?
        .checked_sub(age)
        .filter(|eta| *eta > 0)
}

fn prompt(progress: &CapacityProgress) -> Option<(CapacityPrefill, u128)> {
    let input = progress
        .prefill
        .filter(|input| input.total > 0 && input.processed <= input.total)?;
    let percent = u128::from(input.processed) * 100 / u128::from(input.total);
    Some((input, percent))
}

/// `589,824 tokens (measured) · 1 instance · Resident`, with ` · 2 GPUs`
/// after the instances when the engine runs on several, and `provisional;
/// measured 2026-12-09 on 1 GPU` for a ceiling a measurement on fewer of
/// the GPUs sets.
fn summary_line(summary: &CapacitySummary) -> String {
    let when = if summary.measured_at.is_some() {
        "measured".to_owned()
    } else if let Some((date, measured_on)) = provisional(summary) {
        format!("provisional; measured {date} on {measured_on}")
    } else if summary.automatic {
        "conservative default; not measured".to_owned()
    } else {
        safe_text(&summary.reason)
    };
    let mut line = format!(
        "{} tokens ({when}) · {} instance{}",
        grouped(summary.context_tokens),
        summary.instances,
        if summary.instances == 1 { "" } else { "s" }
    );
    if summary.gpus.len() > 1 {
        line.push_str(&format!(" · {} GPUs", summary.gpus.len()));
    }
    if let Some(memory) = summary.memory_mode() {
        line.push_str(&format!(" · {}", memory.label()));
    }
    line
}

fn chat_name(name: &str) -> String {
    if name.trim().is_empty() {
        "an unnamed chat".into()
    } else {
        safe_text(name)
    }
}

/// The date and GPU count of the measurement on fewer GPUs that sets a
/// provisional ceiling, such as `("2026-12-09", "1 GPU")`, from the
/// daemon's reason `measured on 2026-12-09 on 1 GPU; provisional across 2
/// GPUs until a probe measures them`. The summary has no field for it, so
/// the reason is the daemon's only word; `None` for any other ceiling.
fn provisional(summary: &CapacitySummary) -> Option<(String, String)> {
    if summary.measured_at.is_some() || !summary.automatic {
        return None;
    }
    let (measured, _) = summary.reason.split_once("; provisional across ")?;
    let (date, gpus) = measured.strip_prefix("measured on ")?.split_once(" on ")?;
    Some((safe_text(date), safe_text(gpus)))
}

/// `GPU 0 (…) and GPU 1 (…)`, or `A, B and C`.
fn joined(labels: &[String]) -> String {
    let labels: Vec<String> = labels.iter().map(|label| safe_text(label)).collect();
    match labels.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Match the daemon's plan. A standalone terminal does not link the server.
fn linux_duration(gpus: usize) -> &'static str {
    if gpus > 1 {
        "About 5 minutes, 80 seconds more if the weights are read from disk, at most 40 minutes"
    } else {
        "About 2 minutes, 80 seconds more if the weights are read from disk, at most 20 minutes"
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// A phase as words, as `quip probe` prints it.
fn phase_label(phase: CapacityPhase) -> &'static str {
    match phase {
        CapacityPhase::Requested => "requested",
        CapacityPhase::Pending => "waiting for running work to finish",
        CapacityPhase::Stopping => "stopping the production engine",
        CapacityPhase::Measuring => "measuring",
        CapacityPhase::Deciding => "deciding",
        CapacityPhase::Applying => "applying",
        CapacityPhase::Restoring => "restoring production",
        CapacityPhase::Applied => "applied",
        CapacityPhase::Proposed => "proposed",
        CapacityPhase::Cancelled => "cancelled",
        CapacityPhase::Deferred => "deferred",
        CapacityPhase::Failed => "failed",
        CapacityPhase::Interrupted => "interrupted",
        CapacityPhase::Unknown => "in an unknown phase",
    }
}

/// `1:42` for 102 seconds.
pub(super) fn clock(seconds: u64) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// The banner's dock rows: the offer and how to dismiss it.
pub(super) fn banner_rows(text: &str, width: u16, dismiss: &str) -> Vec<Line<'static>> {
    let muted = role("muted");
    let mut rows = Vec::new();
    // Rows break between words, after a one-column margin on each side.
    let body = usize::from(width).saturating_sub(2).max(1);
    for line in safe_text(text).lines() {
        for row in wrap(&[Span::raw(line.to_owned())], body, Style::default()) {
            rows.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(row.to_string(), role("warning")),
            ]));
        }
    }
    rows.push(hint(&[("/probe", "measure"), (dismiss, "dismiss")], muted));
    rows
}
