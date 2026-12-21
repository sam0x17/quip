//! Saves the live part of a settings edit before the rest. The daemon reads
//! the `immediate` settings, the agent permissions and the Lightpanda
//! switch, at every check, the other settings below `next_turn` at each use,
//! and the prompt and skills at each turn when it reports live settings, so
//! they apply without a restart, also when the rest waits for a restart that
//! a busy daemon refuses.

use super::{EditSession, current_profile, deferred, draft, settings_applied};
use crate::model_cli::Platform;
use quip_runtime::{
    ApplyClass, Settings, SettingsSnapshot, SettingsStamp,
    settings::{
        SettingsChange,
        apply::{applies_live, changes},
    },
};
use quip_tui::settings::{Applied, SaveControl};
use quip_types::DisplayProfile;
use std::{future::Future, pin::Pin};

/// What became of the changes that need a restart.
pub(super) enum Rest {
    /// The daemon runs them. The profile refreshes the terminal's display,
    /// and the note says what they mean for capacity.
    Applied(Option<Box<DisplayProfile>>, Option<String>),
    /// They are saved, and the foreground daemon applies them when it
    /// restarts.
    ForegroundRestart,
    /// They are saved, and applying them failed.
    Pending(String),
}

/// Why the changes that need a restart were not saved.
pub(super) enum Unapplied {
    /// The daemon did not stop because it is working.
    Busy,
    /// The daemon did not stop because a turn waits for the GPU, which it
    /// does not stop doing on its own; the text says why it waits.
    GpuWait(String),
    /// A setup or model download holds its lock.
    Staging,
    Failed(String),
}

impl From<String> for Unapplied {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<&str> for Unapplied {
    fn from(error: &str) -> Self {
        Self::Failed(error.into())
    }
}

/// Added to the message of a save that changes the default model on
/// a managed engine. The daemon reads the installed models again when it does
/// not list the new one yet, and may start an engine generation that serves
/// it, while the turns that wait for it say so.
const DEFAULT_MODEL_SAVED: &str = " A chat without a model of its own moves to the new default \
     once the engine serves it; a chat that chose a model keeps it.";

/// Pair each outcome with the exact revision this save wrote or applied.
/// A partial save or an unverified service activation cannot authorize a probe.
pub(super) type Saved<T> = (T, Option<SettingsStamp>);

pub(super) type RestFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Saved<Rest>, Unapplied>> + Send + 'a>>;

/// Plan leaves belong to the model and sizing change the user reviewed.
fn plan_change(change: &SettingsChange) -> bool {
    change.path == "capacity.plan" || change.path.starts_with("capacity.plan.")
}

impl EditSession {
    /// Saves `candidate`, the edited settings. The changes the daemon reads
    /// after it starts are written first in their own write; `rest` then
    /// saves and applies the other changes against the new revision. A save
    /// with nothing live, or `None` to apply the saved revision, goes to
    /// `rest` alone.
    pub(super) async fn save_candidate<'a>(
        &'a self,
        candidate: Option<Settings>,
        control: &'a SaveControl,
        rest: impl FnOnce(&'a Self, Option<Settings>, &'a SaveControl) -> RestFuture<'a>,
    ) -> Result<Saved<Applied>, String> {
        let (_, baseline) = self.baseline();
        let Some(candidate) = candidate else {
            return whole(rest(self, None, control).await);
        };
        let changed = changes(&baseline, &candidate).map_err(|error| error.to_string())?;
        // A daemon that predates live settings reads the prompt and skills
        // only at startup, and one that cannot be inspected may.
        let turn = if changed
            .iter()
            .any(|change| change.class == ApplyClass::NextTurn)
        {
            Some(self.daemon_reads_turn_settings().await)
        } else {
            None
        };
        let reads_turn = matches!(turn, Some(Ok(true)));
        // The display profile shows the saved compaction, default level and
        // default model, so the terminal reads it again from a daemon that
        // reads them at each turn, as a turn starting now reads them.
        let refresh = reads_turn
            && changed.iter().any(|change| {
                matches!(change.path.split('.').next(), Some("context" | "thinking"))
                    || change.path == "execution.model"
            });
        // A default for a backend unsupported by this host still goes
        // through activation, which refuses the engine.
        let foreign_model = |change: &SettingsChange| {
            change.path == "execution.model"
                && change.class == ApplyClass::NextTurn
                && Platform::managed(&candidate.execution) != Platform::current()
        };
        // When copies or memory need a restart, keep the plan removal in
        // that transaction. A busy daemon must leave the old plan intact.
        let live = |change: &SettingsChange| {
            applies_live(change, reads_turn) && !foreign_model(change) && !plan_change(change)
        };
        let restart = changed
            .iter()
            .any(|change| change.class == ApplyClass::DaemonStart || foreign_model(change));
        if !changed.is_empty() && !restart {
            let message = match turn {
                None | Some(Ok(true)) => {
                    let mut message = LiveChanges::new(&baseline, &candidate, &changed).saved();
                    if baseline.capacity.plan.is_some() && candidate.capacity.plan.is_none() {
                        message.push_str(" The next engine launch uses Automatic.");
                    }
                    if baseline.auto_update && !candidate.auto_update {
                        message.push_str(
                            " Automatic updates are off. Run quip update to check manually.",
                        );
                    }
                    if changed
                        .iter()
                        .any(|change| change.path == "execution.model")
                    {
                        message.push_str(DEFAULT_MODEL_SAVED);
                    }
                    Some(message)
                }
                // The save cannot say the prompt is in effect.
                Some(Err(error)) => Some(format!("Settings saved. Application pending. {error}")),
                Some(Ok(false)) => None,
            };
            if let Some(message) = message {
                control.begin_apply()?;
                let (saved, partial) = self.save_live(&baseline, &candidate).await?;
                if let Some(applied) = partial {
                    return Ok((applied, None));
                }
                // A daemon from before the default model applied at the next
                // turn lists it as waiting for a restart, which the rest
                // applies as before.
                if changed
                    .iter()
                    .any(|change| change.path == "execution.model")
                    && self.daemon_restarts_for("execution.model").await
                {
                    return Ok(after_live(&saved, rest(self, None, control).await));
                }
                let profile = if refresh {
                    current_profile(&self.paths).await
                } else {
                    None
                };
                return Ok((
                    Applied {
                        message,
                        profile,
                        retry: None,
                    },
                    Some(saved.stamp),
                ));
            }
        }
        let applied: Vec<SettingsChange> =
            changed.into_iter().filter(|change| live(change)).collect();
        if applied.is_empty() {
            return whole(rest(self, Some(candidate), control).await);
        }
        // The live write is its own transaction, so it does not end the
        // rest's cancellable preparation, such as a model download.
        if control.cancellation().is_cancelled() {
            return Err("Settings save cancelled.".into());
        }
        let live_settings = baseline
            .with_changes(&baseline, &candidate, live)
            .map_err(|error| error.to_string())?;
        let (saved, partial) = self.save_live(&baseline, &live_settings).await?;
        if let Some(applied) = partial {
            return Ok((applied, None));
        }
        let summary = LiveChanges::new(&baseline, &live_settings, &applied);
        let model = candidate.execution.managed_model() != live_settings.execution.managed_model()
            && candidate
                == Settings {
                    execution: candidate.execution.clone(),
                    ..live_settings.clone()
                };
        // The rest goes onto what the live write left, which keeps changes
        // saved elsewhere since the editor opened.
        let result = match saved
            .settings
            .with_changes(&live_settings, &candidate, |_| true)
        {
            Ok(rest_settings) => rest(self, Some(rest_settings), control).await,
            Err(error) => Err(Unapplied::Failed(error.to_string())),
        };
        let (result, stamp) = match result {
            Ok((rest, stamp)) => (Ok(rest), stamp),
            Err(error) => (Err(error), None),
        };
        let mut applied = summary.with_rest(result, model, &saved);
        if refresh && applied.profile.is_none() {
            applied.profile = current_profile(&self.paths).await;
        }
        Ok((applied, stamp))
    }

    /// Writes the changes `edited` makes to `baseline` onto the current
    /// file and moves the baseline there. Extension switches require the
    /// exact revision the user reviewed. Other edits keep unrelated changes
    /// saved since the editor opened.
    pub(super) async fn save_live(
        &self,
        baseline: &Settings,
        edited: &Settings,
    ) -> Result<(SettingsSnapshot, Option<Applied>), String> {
        let (stamp, store) = (self.baseline().0, self.store.clone());
        let (baseline, edited) = (baseline.clone(), edited.clone());
        let machine = self.machine.clone();
        let config = self.paths.config.clone();
        let (saved, partial) = tokio::task::spawn_blocking(move || {
            // A switch can enable an executable. Bind the whole live write,
            // including a model change or its fallback, to that revision.
            let switching_extensions = edited.extensions != baseline.extensions;
            let write = |settings: &Settings| {
                match &stamp {
                    Some(expected) if switching_extensions => store.update(expected, settings.clone()),
                    Some(_) => store.update_live(&baseline, settings),
                    None => store.initialize(settings.clone()),
                }
                .map_err(|error| error.to_string())
            };
            let Some(model) = edited.execution.managed_model()
                .filter(|id| Some(*id) != baseline.execution.managed_model())
            else {
                return write(&edited).map(|saved| (saved, None));
            };

            // Take the download lock before the settings lock, just like
            // removal. Check the merged destination, then publish only
            // against that exact revision while withdrawal is excluded.
            let save_model = || -> Result<SettingsSnapshot, String> {
                let _lock = store.lock_model_download(model).map_err(|error| {
                    if matches!(&error, quip_runtime::SettingsError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock) {
                        "Settings application deferred. Wait for the running setup or model download, then retry.".to_owned()
                    } else {
                        error.to_string()
                    }
                })?;
                if stamp.is_none() || switching_extensions {
                    machine.check_model(&config, &edited, model)?;
                    return write(&edited);
                }
                let current = store.load().map_err(|error| error.to_string())?;
                let merged = current.settings.with_changes(&baseline, &edited, |_| true)
                    .map_err(|error| error.to_string())?;
                machine.check_model(&config, &merged, model)?;
                store.update(&current.stamp, merged).map_err(|error| error.to_string())
            };
            match save_model() {
                Ok(saved) => Ok((saved, None)),
                Err(error) => {
                    // Keep the old model and its plan together on refusal.
                    // Independent changes such as permissions can still apply.
                    let other = baseline
                        .with_changes(&baseline, &edited, |change| {
                            change.path != "execution.model" && !plan_change(change)
                        })
                        .map_err(|error| error.to_string())?;
                    let applied = changes(&baseline, &other).map_err(|error| error.to_string())?;
                    if applied.is_empty() {
                        return Err(error);
                    }
                    let saved = write(&other)?;
                    let message = LiveChanges::new(&baseline, &other, &applied)
                        .with_rest(Err(Unapplied::Failed(error)), true, &saved);
                    Ok((saved, Some(message)))
                }
            }
        })
        .await
        .map_err(|error| error.to_string())??;
        self.move_baseline(&saved);
        Ok((saved, partial))
    }
}

/// The live write has already moved the editor to the merged revision.
/// Even a refused restart must bring that revision back to the panel.
pub(super) fn after_live(
    saved: &SettingsSnapshot,
    result: Result<Saved<Rest>, Unapplied>,
) -> Saved<Applied> {
    whole(result).unwrap_or_else(|reason| {
        (
            Applied {
                message: format!("Settings saved. {reason}"),
                profile: None,
                retry: Some(draft(&saved.settings)),
            },
            None,
        )
    })
}

/// The messages of a save with no live part, or with its live part saved
/// together with the rest.
fn whole(result: Result<Saved<Rest>, Unapplied>) -> Result<Saved<Applied>, String> {
    let (rest, stamp) = result.map_err(|error| match error {
        Unapplied::Busy => deferred(None),
        Unapplied::GpuWait(wait) => deferred(Some(&wait)),
        Unapplied::Staging => "Settings application deferred. Wait for the running setup or model download, then retry.".into(),
        Unapplied::Failed(error) => error,
    })?;
    let message = match rest {
        Rest::Applied(profile, note) => {
            return Ok((settings_applied(profile.map(|p| *p), note), stamp));
        }
        Rest::ForegroundRestart => {
            "Settings saved. Restart the foreground daemon to apply them.".into()
        }
        Rest::Pending(error) => format!("Settings saved. Application pending. {error}"),
    };
    Ok((
        Applied {
            message,
            profile: None,
            retry: None,
        },
        stamp,
    ))
}

/// The live settings a save changes, for its messages.
struct LiveChanges {
    groups: Vec<Group>,
    /// The agent permissions changed; `true` when a capability was removed.
    permissions: Option<bool>,
    /// New turns read some of the changes.
    turn: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Permissions,
    /// `[agents]` beyond the permissions: fan-out, depth or workspace.
    Agents,
    Lightpanda,
    Prompt,
    Skills,
    Appearance,
    AutoUpdate,
    /// `[retry]`, which a run reads at its next failed model request.
    Retry,
    Reasoning,
    /// Goal recovery, which reads its setting when a daemon starts.
    Goals,
    /// A setting the editor does not show.
    Other,
}

impl Group {
    /// The group of a changed path. Settings fields and the keys below
    /// `[agents]` are bare keys, so the path splits at its dots there.
    fn of(path: &str) -> Self {
        let mut keys = path.split('.');
        match (keys.next(), keys.next()) {
            (Some("agents"), Some("permissions")) => Self::Permissions,
            (Some("agents"), _) => Self::Agents,
            (Some("lightpanda"), None) => Self::Lightpanda,
            (Some("system_prompt"), None) => Self::Prompt,
            (Some("skills"), _) => Self::Skills,
            (Some("appearance"), _) => Self::Appearance,
            (Some("auto_update"), None) => Self::AutoUpdate,
            (Some("retry"), _) => Self::Retry,
            (Some("reasoning"), _) => Self::Reasoning,
            (Some("goals"), _) => Self::Goals,
            _ => Self::Other,
        }
    }

    /// The name at the start of a sentence and within one.
    fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Permissions => ("Agent permissions", "agent permissions"),
            Self::Agents => ("Agent settings", "agent settings"),
            Self::Lightpanda => ("Lightpanda setting", "Lightpanda setting"),
            Self::Prompt => ("System prompt additions", "system prompt additions"),
            Self::Skills => ("Skill settings", "skill settings"),
            Self::Appearance => ("Appearance", "appearance"),
            Self::AutoUpdate => ("Automatic update setting", "automatic update setting"),
            Self::Retry => ("Retry setting", "retry setting"),
            Self::Reasoning => ("Local Qwen safeguards", "local Qwen safeguards"),
            Self::Goals => ("Goal recovery setting", "goal recovery setting"),
            Self::Other => ("Settings", "settings"),
        }
    }
}

impl LiveChanges {
    /// `changes` are those from `baseline` to `live`.
    fn new(baseline: &Settings, live: &Settings, changes: &[SettingsChange]) -> Self {
        let (before, after) = (baseline.agents.permissions, live.agents.permissions);
        let permissions = (after != before).then(|| !after.allows(before));
        let mut groups: Vec<Group> = Vec::new();
        for change in changes {
            let group = Group::of(&change.path);
            if !groups.contains(&group) {
                groups.push(group);
            }
        }
        // Other agent settings name the group, permissions included.
        if groups.contains(&Group::Agents) {
            groups.retain(|group| *group != Group::Permissions);
        }
        let order = [
            Group::Agents,
            Group::Permissions,
            Group::Lightpanda,
            Group::Prompt,
            Group::Skills,
            Group::Appearance,
            Group::AutoUpdate,
            Group::Retry,
            Group::Reasoning,
            Group::Goals,
            Group::Other,
        ];
        groups.sort_by_key(|group| order.iter().position(|next| next == group));
        Self {
            groups,
            permissions,
            turn: changes
                .iter()
                .any(|change| change.class == ApplyClass::NextTurn),
        }
    }

    /// The message of a save whose changes all apply without a restart.
    fn saved(&self) -> String {
        let timing = |narrowed: bool| {
            if narrowed {
                "apply at the next tool call. Commands already running are not stopped."
            } else {
                "apply at the next tool call, including in running chats."
            }
        };
        match (self.permissions, self.groups.as_slice()) {
            (Some(narrowed), [Group::Permissions]) => {
                format!("Agent permissions saved. They {}", timing(narrowed))
            }
            (Some(narrowed), [Group::Agents]) => {
                format!("Agent settings saved. Permissions {}", timing(narrowed))
            }
            (Some(narrowed), _) if self.turn => format!(
                "Settings saved. Agent permissions apply at the next tool call; new turns use the other changes.{}",
                if narrowed {
                    " Commands already running are not stopped."
                } else {
                    ""
                }
            ),
            (Some(narrowed), _) => {
                format!("Settings saved. Agent permissions {}", timing(narrowed))
            }
            (None, _) if self.turn => "Settings saved. New turns use them.".into(),
            (None, [Group::Agents]) => "Agent settings saved.".into(),
            (None, [Group::Appearance]) => "Appearance saved.".into(),
            (None, [Group::Lightpanda]) => "Lightpanda setting saved.".into(),
            (None, [Group::Retry]) => "Retry setting saved.".into(),
            (None, [Group::Reasoning]) => {
                "Local Qwen safeguards saved for the next request.".into()
            }
            (None, [Group::Goals]) => {
                "Settings saved. Goal recovery uses it at the next daemon start.".into()
            }
            _ => "Settings saved.".into(),
        }
    }

    /// The message of a save whose live part was written before `rest`
    /// saved or applied the other changes. When those were not saved, the
    /// editor stays open on `saved` for a retry.
    fn with_rest(
        &self,
        rest: Result<Rest, Unapplied>,
        model: bool,
        saved: &SettingsSnapshot,
    ) -> Applied {
        let applied = match self.groups.as_slice() {
            groups if groups.contains(&Group::Other) => "Live settings applied.".into(),
            [group] => format!("{} applied.", group.names().0),
            [first, second] => format!("{} and {} applied.", first.names().0, second.names().1),
            _ => "Live settings applied.".into(),
        };
        let (message, retry) = match rest {
            Ok(Rest::Applied(profile, note)) => return settings_applied(profile.map(|p| *p), note),
            Ok(Rest::ForegroundRestart) => (
                format!("{applied} Restart the foreground daemon to apply the other changes."),
                false,
            ),
            Ok(Rest::Pending(error)) => {
                (format!("{applied} Other changes pending: {error}"), false)
            }
            Err(Unapplied::Busy) => (
                format!(
                    "{applied} {} not applied because the daemon is busy. Retry Save and apply after the current work finishes.",
                    if model {
                        "The model change was"
                    } else {
                        "The other changes were"
                    }
                ),
                true,
            ),
            Err(Unapplied::GpuWait(wait)) => (
                format!(
                    "{applied} {} not applied because a turn is waiting for the GPU. {wait} Cancel that turn, then retry Save and apply.",
                    if model {
                        "The model change was"
                    } else {
                        "The other changes were"
                    }
                ),
                true,
            ),
            Err(Unapplied::Staging) => (
                format!(
                    "{applied} The other changes wait for the running setup or model download. Retry after it finishes."
                ),
                true,
            ),
            Err(Unapplied::Failed(error)) => (
                format!("{applied} Other changes not applied: {error}"),
                true,
            ),
        };
        Applied {
            message,
            profile: None,
            retry: retry.then(|| draft(&saved.settings)),
        }
    }
}
