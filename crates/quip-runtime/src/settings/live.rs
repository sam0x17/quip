//! The saved settings a running daemon reads after it starts.
//!
//! A daemon fixes the settings it reads only at startup. It reads the custom
//! prompt, the skill settings, `[context]`, `[thinking]` and, on a managed
//! engine, `execution.model` again whenever a run is prepared, through
//! [`LiveSettings::current`], including a child run, which can therefore see
//! a newer save than its parent, and `[providers]` at every model request
//! and model listing of a chat. A Claude Code or Codex import reads the
//! custom prompt again when it is inspected and when it is committed, since
//! the prompt counts against the new chat's room. A read costs what
//! [`SettingsStore::load_cached`] costs: a few metadata calls while the file
//! is unchanged, and a read, hash and parse after a save. Run preparation
//! pays that on the daemon loop, as it pays its environment load; lifecycle
//! inspections and imports read on a blocking thread. A run reads `[images]`
//! again before each model request, on its own task, as it samples the agent
//! permissions before each tool call. `[goals]` is read once, by goal
//! recovery when the daemon starts. A run reads `[retry]` at each failed
//! model request, through [`LiveSettings::retry_policy`], on its own task,
//! and `steering_mode` and `follow_up_mode` at each point where it takes
//! queued input, through [`HotSettings::queue`].

use super::{
    RetrySettings, Settings, SettingsError, SettingsSnapshot, SettingsStamp, SettingsStore,
    SkillPreferences, apply::restart_pending,
};
use quip_types::{
    ContextPreferences, GoalPreferences, ImagePreferences, LiveSettingsStatus, QueueModes,
    SecurityPreferences, ThinkingPreferences,
};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// What a daemon was started from. Restart reports compare saved settings
/// with `captured`, so command-line overrides never look like pending
/// changes.
pub struct SettingsBaseline {
    store: SettingsStore,
    captured: Option<SettingsSnapshot>,
    effective: Settings,
}

impl SettingsBaseline {
    pub(crate) fn unmodified_stamp(&self) -> Option<&SettingsStamp> {
        self.captured
            .as_ref()
            .filter(|saved| saved.settings == self.effective)
            .map(|saved| &saved.stamp)
    }

    /// `captured` is the snapshot the daemon loaded, if a file existed, and
    /// `effective` the settings it runs with, including overrides. Overrides
    /// change only `[execution]`, so the turn settings come from `effective`.
    pub fn new(
        store: SettingsStore,
        captured: Option<SettingsSnapshot>,
        effective: Settings,
    ) -> Self {
        Self {
            store,
            captured,
            effective,
        }
    }
}

/// The settings one turn reads when it starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotSettings {
    /// Increases only when a value below that a turn prepares or caches
    /// changes. Queue modes and reasoning safeguards are sampled separately
    /// at each input boundary and each model request respectively.
    pub generation: u64,
    /// The newest valid saved revision these values came from.
    pub stamp: Option<SettingsStamp>,
    /// Shared by the turns that use it, and kept across saves that leave
    /// it unchanged, so a long prompt is copied only when it changes.
    pub custom_system_prompt: Arc<str>,
    pub skills: SkillPreferences,
    /// Automatic compaction and its budgets.
    pub context: ContextPreferences,
    /// The default thinking level and the levels saved for each model.
    pub thinking: ThinkingPreferences,
    /// Local Qwen safeguards, sampled for each model request.
    pub reasoning: quip_types::ReasoningSettings,
    /// The saved default for chats without a model of their own. Managed
    /// engines can serve a new default at the next turn.
    pub default_model: Option<String>,
    /// Whether images reach the model. Runs read it before each model
    /// request, not only when they start.
    pub images: ImagePreferences,
    /// The external providers. A chat reads them at every model request.
    pub providers: super::ProvidersSettings,
    /// Read before each model request, so a change applies mid-turn.
    pub security: SecurityPreferences,
    /// `steering_mode` and `follow_up_mode`, read wherever a run takes
    /// queued input, so a change applies at the next such point, also
    /// mid-turn. A change to them alone leaves `generation` as it was:
    /// nothing a turn prepares or caches depends on them.
    pub queue: QueueModes,
}

pub struct LiveSettings {
    store: SettingsStore,
    structural: Option<SettingsStamp>,
    /// The saved settings at startup, or the defaults without a file.
    baseline: Settings,
    /// The `[goals]` settings the daemon started with.
    goals: GoalPreferences,
    /// A default can change live only within the running execution mode.
    execution_mode: &'static str,
    state: Mutex<LiveState>,
}

struct LiveState {
    current: Arc<HotSettings>,
    /// `[retry]`, kept apart from [`HotSettings`] so that a change to it
    /// gives no turn a new generation.
    retry: RetrySettings,
    /// A settings file has been read. Its removal afterwards is an error.
    loaded: bool,
    seen: Option<SettingsStamp>,
    restart_pending: Vec<String>,
    error: Option<String>,
}

impl LiveSettings {
    pub fn new(baseline: SettingsBaseline) -> Self {
        let SettingsBaseline {
            store,
            captured,
            effective,
        } = baseline;
        let retry = effective.retry;
        let queue = effective.queue_modes();
        let execution_mode = effective.execution.mode();
        let default_model = effective.execution.managed_model().map(str::to_owned);
        let structural = captured.as_ref().map(|snapshot| snapshot.stamp.clone());
        let goals = effective.goals;
        let current = HotSettings {
            generation: 0,
            stamp: structural.clone(),
            custom_system_prompt: effective.system_prompt.into(),
            skills: effective.skills,
            context: effective.context,
            default_model,
            thinking: effective.thinking,
            reasoning: effective.reasoning,
            images: effective.images,
            queue,
            providers: effective.providers,
            security: effective.security,
        };
        Self {
            store,
            execution_mode,
            state: Mutex::new(LiveState {
                current: Arc::new(current),
                retry,
                loaded: captured.is_some(),
                seen: structural.clone(),
                restart_pending: Vec::new(),
                error: None,
            }),
            structural,
            baseline: captured
                .map(|snapshot| snapshot.settings)
                .unwrap_or_default(),
            goals,
        }
    }

    /// The `[goals]` settings the daemon started with. Goal recovery reads
    /// them once, at startup, so a later save applies at the next start.
    pub fn goals_at_startup(&self) -> GoalPreferences {
        self.goals
    }

    /// The values a turn starting now uses. Invalid or removed settings keep
    /// the last valid values.
    pub fn current(&self) -> Arc<HotSettings> {
        Arc::clone(&self.refresh().current)
    }

    /// The last settings a turn or control request observed. Monitoring
    /// skips a busy refresh and never initiates a settings read.
    pub(crate) fn observed(&self) -> Option<Arc<HotSettings>> {
        self.state
            .try_lock()
            .ok()
            .map(|state| state.current.clone())
    }

    /// Read queue modes and retry state from a single valid revision.
    pub(crate) fn turn_preferences(
        &self,
        encourage_side_agents: bool,
    ) -> quip_types::ChatTurnPreferences {
        let state = self.refresh();
        quip_types::ChatTurnPreferences {
            steering: state.current.queue.steering,
            follow_up: state.current.queue.follow_up,
            auto_retry: state.retry.enabled,
            default_encourage_side_agents: Some(encourage_side_agents),
        }
    }

    /// The retry policy for a model request that failed now. Invalid or
    /// removed settings keep the last valid policy: retry grants nothing, so
    /// it does not fail closed as a permission does.
    pub fn retry_policy(&self) -> quip_agent::executor::RetryPolicy {
        self.refresh().retry.policy()
    }

    /// Both applied revisions, as an inspection reports them.
    pub fn status(&self) -> LiveSettingsStatus {
        let state = self.refresh();
        LiveSettingsStatus {
            structural: self.structural.as_ref().map(SettingsStamp::to_revision),
            hot: state.current.stamp.as_ref().map(SettingsStamp::to_revision),
            restart_pending: state.restart_pending.clone(),
            error: state.error.clone(),
        }
    }

    fn refresh(&self) -> MutexGuard<'_, LiveState> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match self.store.load_cached() {
            Ok(snapshot) => state.observe(&self.baseline, &snapshot, self.execution_mode),
            // Before any file exists the daemon runs on its startup values.
            Err(SettingsError::Missing) if !state.loaded => state.error = None,
            Err(SettingsError::Missing) => {
                state.error = Some(
                    "the settings file was removed; the daemon keeps its last valid settings"
                        .into(),
                );
            }
            Err(error) => state.error = Some(error.to_string()),
        }
        state
    }
}

impl LiveState {
    fn observe(&mut self, baseline: &Settings, snapshot: &SettingsSnapshot, execution_mode: &str) {
        self.loaded = true;
        if self.seen.as_ref() != Some(&snapshot.stamp) {
            match restart_pending(baseline, &snapshot.settings) {
                Ok(paths) => self.restart_pending = paths,
                Err(error) => {
                    self.error = Some(error.to_string());
                    return;
                }
            }
            let settings = &snapshot.settings;
            self.retry = settings.retry;
            let prompt = match &self.current.custom_system_prompt {
                kept if **kept == *settings.system_prompt => Arc::clone(kept),
                _ => settings.system_prompt.as_str().into(),
            };
            // A save that moves to another engine applies at the next start,
            // so the daemon keeps its default until then.
            let default_model = if settings.execution.mode() == execution_mode {
                settings.execution.managed_model().map(str::to_owned)
            } else {
                self.current.default_model.clone()
            };
            let changed = !Arc::ptr_eq(&prompt, &self.current.custom_system_prompt)
                || settings.skills != self.current.skills
                || settings.context != self.current.context
                || settings.thinking != self.current.thinking
                || settings.images != self.current.images
                || settings.providers != self.current.providers
                || settings.security != self.current.security
                || default_model != self.current.default_model;
            self.current = Arc::new(HotSettings {
                generation: self.current.generation + u64::from(changed),
                stamp: Some(snapshot.stamp.clone()),
                custom_system_prompt: prompt,
                skills: settings.skills.clone(),
                context: settings.context,
                default_model,
                thinking: settings.thinking.clone(),
                reasoning: settings.reasoning,
                images: settings.images,
                providers: settings.providers.clone(),
                security: settings.security,
                queue: settings.queue_modes(),
            });
            self.seen = Some(snapshot.stamp.clone());
        }
        self.error = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_agent::executor::RetryPolicy;

    fn store() -> (tempfile::TempDir, SettingsStore) {
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        (root, store)
    }

    fn started(store: &SettingsStore) -> LiveSettings {
        let captured = store.load().ok();
        let effective = captured
            .as_ref()
            .map(|snapshot| snapshot.settings.clone())
            .unwrap_or_default();
        LiveSettings::new(SettingsBaseline::new(store.clone(), captured, effective))
    }

    #[test]
    fn local_reasoning_is_live_without_rebuilding_the_turn() {
        let (_root, store) = store();
        let first = store.initialize(Settings::default()).unwrap();
        let live = started(&store);
        let before = live.current();
        let mut settings = first.settings.clone();
        settings.reasoning = quip_types::ReasoningSettings {
            budget_percent: 0,
            loop_guard: false,
            loop_window_bytes: 32768,
        };
        let saved = store.update(&first.stamp, settings).unwrap();
        let hot = live.current();
        assert_eq!(hot.reasoning, saved.settings.reasoning);
        assert_eq!(hot.generation, before.generation);
        assert_eq!(hot.stamp.as_ref(), Some(&saved.stamp));
        assert!(live.status().restart_pending.is_empty());
        assert_eq!(started(&store).current().reasoning, hot.reasoning);
        let path = saved.origin.join("settings.toml");
        std::fs::write(
            path,
            saved
                .toml
                .replace("budget_percent = 0", "budget_percent = 100"),
        )
        .unwrap();
        assert_eq!(live.current().reasoning, hot.reasoning);
        assert!(
            live.status()
                .error
                .unwrap()
                .contains("reasoning.budget_percent")
        );
    }

    #[test]
    fn hot_values_follow_saves_and_restart_paths_compare_with_startup() {
        let (_root, store) = store();
        let first = store
            .initialize(Settings {
                system_prompt: "before".into(),
                ..Settings::default()
            })
            .unwrap();
        let live = started(&store);
        let initial = live.current();
        assert_eq!(initial.generation, 0);
        assert_eq!(initial.stamp, Some(first.stamp.clone()));
        assert_eq!(live.status().hot, live.status().structural);

        let mut settings = first.settings.clone();
        settings.system_prompt = "after".into();
        settings.skills.codex = false;
        let second = store.update(&first.stamp, settings.clone()).unwrap();
        let hot = live.current();
        assert_eq!(hot.generation, 1);
        assert_eq!(&*hot.custom_system_prompt, "after");
        assert!(!hot.skills.codex);
        let status = live.status();
        assert_eq!(status.hot, Some(second.stamp.to_revision()));
        assert_eq!(status.structural, Some(first.stamp.to_revision()));
        assert!(status.restart_pending.is_empty());

        // A change nothing in a turn reads moves the stamp, not the generation.
        settings.lightpanda_idle_timeout_seconds = 5;
        let third = store.update(&second.stamp, settings.clone()).unwrap();
        let hot = live.current();
        assert_eq!(hot.generation, 1);
        assert_eq!(hot.stamp, Some(third.stamp.clone()));
        assert_eq!(
            live.status().restart_pending,
            ["lightpanda_idle_timeout_seconds"]
        );

        // Returning to the startup value clears the pending restart.
        settings.lightpanda_idle_timeout_seconds = first.settings.lightpanda_idle_timeout_seconds;
        store.update(&third.stamp, settings).unwrap();
        assert!(live.status().restart_pending.is_empty());
    }

    /// Turns share the custom prompt. A save that leaves it unchanged keeps
    /// the copy they share, so a long prompt is not copied again; a save
    /// that changes it replaces the copy.
    #[test]
    fn an_unchanged_custom_prompt_keeps_its_shared_copy_across_saves() {
        let (_root, store) = store();
        let first = store
            .initialize(Settings {
                system_prompt: "Keep each rule short. ".repeat(2_000),
                ..Settings::default()
            })
            .unwrap();
        let live = started(&store);
        let initial = live.current();

        let mut settings = first.settings.clone();
        settings.skills.codex = false;
        let second = store.update(&first.stamp, settings.clone()).unwrap();
        let hot = live.current();
        assert_eq!(hot.generation, 1);
        assert!(Arc::ptr_eq(
            &hot.custom_system_prompt,
            &initial.custom_system_prompt
        ));

        settings
            .system_prompt
            .push_str("Name each file you change.");
        store.update(&second.stamp, settings.clone()).unwrap();
        let hot = live.current();
        assert_eq!(hot.generation, 2);
        assert!(!Arc::ptr_eq(
            &hot.custom_system_prompt,
            &initial.custom_system_prompt
        ));
        assert_eq!(*hot.custom_system_prompt, *settings.system_prompt);
    }

    #[test]
    fn a_saved_context_change_gives_the_next_turn_a_new_generation() {
        let (_root, store) = store();
        let first = store.initialize(Settings::default()).unwrap();
        let live = started(&store);
        assert_eq!(live.current().context, ContextPreferences::default());
        let mut settings = first.settings.clone();
        settings.context.auto_compaction = false;
        settings.context.reserve_tokens = Some(4_096);
        let second = store.update(&first.stamp, settings.clone()).unwrap();
        let hot = live.current();
        assert_eq!(hot.generation, 1);
        assert_eq!(hot.context, settings.context);
        assert!(live.status().restart_pending.is_empty());

        settings.context.reconstruction_tokens = Some(32_768);
        let third = store.update(&second.stamp, settings.clone()).unwrap();
        let hot = live.current();
        assert_eq!(hot.generation, 2);
        assert_eq!(hot.context, settings.context);
        assert!(live.status().restart_pending.is_empty());

        settings.context.recent_tool_tokens = Some(4_096);
        store.update(&third.stamp, settings.clone()).unwrap();
        let hot = live.current();
        assert_eq!(hot.generation, 3);
        assert_eq!(hot.context, settings.context);
        assert!(live.status().restart_pending.is_empty());
    }

    #[test]
    fn a_saved_thinking_change_gives_the_next_turn_a_new_generation() {
        let (_root, store) = store();
        let first = store.initialize(Settings::default()).unwrap();
        let live = started(&store);
        assert_eq!(live.current().thinking, ThinkingPreferences::default());
        let mut settings = first.settings.clone();
        settings.thinking.default = Some(quip_types::ThinkingLevel::Medium);
        let second = store.update(&first.stamp, settings.clone()).unwrap();
        let hot = live.current();
        assert_eq!(hot.generation, 1);
        assert_eq!(hot.thinking, settings.thinking);
        settings
            .thinking
            .models
            .insert("local-qwen4".into(), "max".into());
        store.update(&second.stamp, settings.clone()).unwrap();
        let hot = live.current();
        assert_eq!(hot.generation, 2);
        assert_eq!(hot.thinking.models["local-qwen4"], "max");
        assert!(live.status().restart_pending.is_empty());
    }

    /// A managed engine follows the saved default at each turn until a
    /// change of backend, when it keeps its last default until restart.
    #[test]
    fn managed_engines_follow_the_saved_default_only_in_their_own_mode() {
        use crate::settings::{ExecutionSettings, ManagedLlamaSettings, ManagedOmlxSettings};
        let omlx = |model: &str| {
            let mut managed = ManagedOmlxSettings::new("/venv/bin/python".into());
            managed.model = model.into();
            Settings {
                execution: ExecutionSettings::ManagedOmlx(managed),
                ..Settings::default()
            }
        };
        let (_root, store) = store();
        let first = store.initialize(omlx("qwen4-abliterated")).unwrap();
        let live = started(&store);
        assert_eq!(
            live.current().default_model.as_deref(),
            Some("qwen4-abliterated")
        );
        let second = store.update(&first.stamp, omlx("qwen4-standard")).unwrap();
        let hot = live.current();
        assert_eq!(hot.default_model.as_deref(), Some("qwen4-standard"));
        assert_eq!(hot.generation, 1);
        assert!(live.status().restart_pending.is_empty());

        // Moving to managed llama.cpp waits for the daemon to start, and
        // the daemon keeps the default it had.
        let llama = Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
            ..Settings::default()
        };
        store.update(&second.stamp, llama).unwrap();
        let hot = live.current();
        assert_eq!(hot.default_model.as_deref(), Some("qwen4-standard"));
        assert_eq!(hot.generation, 1);
        assert!(!live.status().restart_pending.is_empty());

        // After restart, the running Linux backend follows its own
        // default and ignores a later change back to the Mac backend.
        let live = started(&store);
        assert_eq!(
            live.current().default_model.as_deref(),
            Some("qwen4-abliterated")
        );
        let first = store.load().unwrap();
        let mut moved = first.settings;
        if let ExecutionSettings::ManagedLlamaCpp(managed) = &mut moved.execution {
            managed.model = "qwen4-standard".into();
        }
        let saved = store.update(&first.stamp, moved).unwrap();
        let hot = live.current();
        assert_eq!(hot.default_model.as_deref(), Some("qwen4-standard"));
        assert_eq!(hot.generation, 1);
        assert!(live.status().restart_pending.is_empty());
        store
            .update(&saved.stamp, omlx("qwen4-abliterated"))
            .unwrap();
        let hot = live.current();
        assert_eq!(hot.default_model.as_deref(), Some("qwen4-standard"));
        assert_eq!(hot.generation, 1);
        assert!(!live.status().restart_pending.is_empty());
    }

    #[test]
    fn a_saved_image_change_is_read_at_once() {
        let (_root, store) = store();
        let first = store.initialize(Settings::default()).unwrap();
        let live = started(&store);
        assert!(!live.current().images.block_images);
        let mut settings = first.settings.clone();
        settings.images.block_images = true;
        store.update(&first.stamp, settings).unwrap();
        let hot = live.current();
        assert!(hot.images.block_images);
        assert_eq!(hot.generation, 1);
        assert!(live.status().restart_pending.is_empty());
    }

    #[test]
    fn a_saved_retry_change_applies_at_the_next_failure_without_a_new_generation() {
        let (_root, store) = store();
        let first = store.initialize(Settings::default()).unwrap();
        let live = started(&store);
        assert_eq!(live.retry_policy(), RetryPolicy::BASELINE);

        let mut settings = first.settings.clone();
        settings.retry.enabled = false;
        let second = store.update(&first.stamp, settings.clone()).unwrap();
        assert_eq!(live.retry_policy().ceiling(), 0);
        let hot = live.current();
        assert_eq!(hot.generation, 0, "no turn reads it when it starts");
        assert_eq!(hot.stamp, Some(second.stamp.clone()));
        assert!(live.status().restart_pending.is_empty());

        settings.retry = RetrySettings {
            enabled: true,
            max_retries: 5,
            base_delay_ms: 500,
            max_delay_ms: 1_000,
        };
        store.update(&second.stamp, settings).unwrap();
        assert_eq!(
            live.retry_policy(),
            RetryPolicy {
                enabled: true,
                max_retries: 5,
                base_delay_ms: 500,
                max_delay_ms: 1_000,
            }
        );
        assert_eq!(live.current().generation, 0);
    }

    #[test]
    fn a_saved_queue_mode_applies_at_once_without_a_new_generation() {
        let (_root, store) = store();
        let first = store.initialize(Settings::default()).unwrap();
        let live = started(&store);
        assert_eq!(live.current().queue, QueueModes::default());

        let mut settings = first.settings.clone();
        settings.steering_mode = quip_types::QueueMode::OneAtATime;
        let second = store.update(&first.stamp, settings.clone()).unwrap();
        let hot = live.current();
        assert_eq!(hot.queue.steering, quip_types::QueueMode::OneAtATime);
        assert_eq!(hot.queue.follow_up, quip_types::QueueMode::All);
        assert_eq!(hot.generation, 0, "nothing a turn caches depends on it");
        assert_eq!(hot.stamp, Some(second.stamp.clone()));
        assert!(live.status().restart_pending.is_empty());

        settings.follow_up_mode = quip_types::QueueMode::OneAtATime;
        let third = store.update(&second.stamp, settings).unwrap();
        assert_eq!(
            live.current().queue,
            QueueModes {
                steering: quip_types::QueueMode::OneAtATime,
                follow_up: quip_types::QueueMode::OneAtATime,
            }
        );

        // An invalid file keeps the last valid modes.
        let path = third.origin.join("settings.toml");
        let invalid = third
            .toml
            .replace("follow_up_mode = \"one-at-a-time\"", "follow_up_mode = 2");
        assert_ne!(invalid, third.toml);
        std::fs::write(&path, invalid).unwrap();
        assert!(live.status().error.is_some());
        assert_eq!(
            live.current().queue.follow_up,
            quip_types::QueueMode::OneAtATime
        );
    }

    #[test]
    fn invalid_or_removed_settings_keep_the_last_valid_retry_policy() {
        let (_root, store) = store();
        let mut settings = Settings::default();
        settings.retry.max_retries = 4;
        let first = store.initialize(settings).unwrap();
        let live = started(&store);
        assert_eq!(live.retry_policy().max_retries, 4);

        let path = first.origin.join("settings.toml");
        let invalid = first.toml.replace("max_retries = 4", "max_retries = 11");
        assert_ne!(invalid, first.toml);
        std::fs::write(&path, invalid).unwrap();
        let error = live.status().error.unwrap();
        assert!(error.contains("retry.max_retries"), "{error}");
        assert!(!error.contains("11"), "{error}");
        assert_eq!(live.retry_policy().max_retries, 4);

        std::fs::remove_file(&path).unwrap();
        assert!(live.status().error.unwrap().contains("removed"));
        assert_eq!(live.retry_policy().max_retries, 4);
    }

    #[test]
    fn invalid_or_removed_settings_keep_the_last_valid_values() {
        let (_root, store) = store();
        let first = store
            .initialize(Settings {
                system_prompt: "kept".into(),
                ..Settings::default()
            })
            .unwrap();
        let live = started(&store);
        let path = first.origin.join("settings.toml");
        std::fs::write(&path, "schema_version = 1\nrevision = 1\n[unknown]\n").unwrap();
        let status = live.status();
        assert!(status.error.as_deref().unwrap().contains("unknown"));
        assert_eq!(status.hot, Some(first.stamp.to_revision()));
        assert_eq!(&*live.current().custom_system_prompt, "kept");

        std::fs::write(&path, &first.toml).unwrap();
        assert_eq!(live.status().error, None);

        std::fs::remove_file(&path).unwrap();
        let status = live.status();
        assert!(status.error.as_deref().unwrap().contains("removed"));
        assert_eq!(&*live.current().custom_system_prompt, "kept");
    }

    #[test]
    fn a_daemon_started_without_a_file_uses_its_startup_values_until_one_appears() {
        let (_root, store) = store();
        let live = LiveSettings::new(SettingsBaseline::new(
            store.clone(),
            None,
            Settings {
                system_prompt: "startup".into(),
                retry: RetrySettings {
                    enabled: false,
                    ..RetrySettings::default()
                },
                ..Settings::default()
            },
        ));
        assert_eq!(&*live.current().custom_system_prompt, "startup");
        assert_eq!(live.retry_policy().ceiling(), 0);
        let status = live.status();
        assert_eq!(
            (status.structural, status.hot, status.error),
            (None, None, None)
        );

        let created = store
            .initialize(Settings {
                system_prompt: "saved".into(),
                ..Settings::default()
            })
            .unwrap();
        let hot = live.current();
        assert_eq!(&*hot.custom_system_prompt, "saved");
        assert_eq!(hot.stamp, Some(created.stamp));
        assert_eq!(hot.generation, 1);
        assert_eq!(live.retry_policy(), RetryPolicy::BASELINE);
    }
}
