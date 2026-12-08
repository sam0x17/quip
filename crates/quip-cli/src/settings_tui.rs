//! Settings persistence and service activation for the terminal settings editor.

use quip_models::catalog::MODEL_CATALOG;
use quip_runtime::{
    AppliedSettings, Client, CredentialMode, ExecutionSettings, RuntimePaths, Settings,
    SettingsError, SettingsSnapshot, SettingsStamp, SettingsStore,
    engine::omlx::maximum_instances,
    lifecycle_status,
    service::{ServiceManager, ServiceSpec, SystemCommandRunner},
};
use quip_tui::settings::{
    Applied, Draft, ManagedOmlxDraft, ModelSummary, SaveFuture, Session, Snapshot, Source,
};
use quip_types::{ClientAction, DisplayProfile, LifecycleStatus, ServerResult};
use std::{path::PathBuf, sync::Arc, time::Duration};

pub(crate) struct SettingsSource;

impl Source for SettingsSource {
    fn external_editor(&self, paths: &RuntimePaths) -> Result<Option<String>, String> {
        let store = SettingsStore::open(&paths.config).map_err(|error| error.to_string())?;
        match store.load() {
            Ok(snapshot) => Ok(snapshot
                .settings
                .external_editor
                .filter(|command| !command.trim().is_empty())),
            Err(SettingsError::Missing) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn open(&self, paths: &RuntimePaths) -> Result<Snapshot, String> {
        let store = SettingsStore::open(&paths.config).map_err(|error| error.to_string())?;
        let (stamp, original) = match store.load() {
            Ok(snapshot) => (Some(snapshot.stamp), snapshot.settings),
            Err(SettingsError::Missing) => (None, Settings::default()),
            Err(error) => return Err(error.to_string()),
        };
        let (model_alias, managed_omlx, max_instances) = match &original.execution {
            ExecutionSettings::ExternalQwen(external) => (Some(external.model.clone()), None, None),
            ExecutionSettings::ManagedOmlx(managed) => (
                Some(managed.model.clone()),
                Some(ManagedOmlxDraft {
                    instances: managed.instances,
                    idle_timeout_seconds: managed.idle_timeout_seconds,
                }),
                maximum_instances().ok(),
            ),
            ExecutionSettings::JournalOnly => (None, None, None),
        };
        let draft = Draft {
            model_alias,
            managed_omlx,
            lightpanda: original
                .lightpanda_executable
                .as_ref()
                .map(|_| original.lightpanda),
            system_prompt: original.system_prompt.clone(),
            skills_enabled: original.skills.enabled,
            codex_skills: original.skills.codex,
            claude_skills: original.skills.claude,
            additional_skill_dirs: original.skills.additional_dirs.clone(),
        };
        let models = MODEL_CATALOG
            .iter()
            .map(|entry| ModelSummary {
                id: entry.id,
                name: entry.name,
            })
            .collect();
        Ok(Snapshot {
            draft,
            models,
            max_instances,
            session: Arc::new(EditSession {
                paths: paths.clone(),
                store,
                stamp,
                original,
                max_instances,
            }),
        })
    }
}

struct EditSession {
    paths: RuntimePaths,
    store: SettingsStore,
    stamp: Option<SettingsStamp>,
    original: Settings,
    max_instances: Option<u32>,
}

impl Session for EditSession {
    fn validate(&self, draft: &Draft) -> Result<(), String> {
        self.candidate(draft).map(|_| ())
    }

    fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture {
        Box::pin(async move {
            let settings = draft
                .as_ref()
                .map(|draft| self.candidate(draft))
                .transpose()?;
            let only_lightpanda = settings.as_ref().is_some_and(|candidate| {
                candidate.lightpanda != self.original.lightpanda
                    && *candidate
                        == Settings {
                            lightpanda: candidate.lightpanda,
                            ..self.original.clone()
                        }
            });
            let store = self.store.clone();
            let stamp = self.stamp.clone();
            let snapshot = tokio::task::spawn_blocking(move || match (stamp, settings) {
                (Some(stamp), Some(settings)) => store.update(&stamp, settings),
                (None, Some(settings)) => store.initialize(settings),
                (Some(stamp), None) => {
                    let snapshot = store.load()?;
                    if snapshot.stamp != stamp {
                        return Err(SettingsError::Conflict);
                    }
                    Ok(snapshot)
                }
                (None, None) => Err(SettingsError::Missing),
            })
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
            if only_lightpanda {
                return Ok(Applied {
                    message: "Lightpanda setting saved.".into(),
                    profile: None,
                });
            }
            Ok(self.apply(&snapshot).await)
        })
    }
}

impl EditSession {
    fn candidate(&self, draft: &Draft) -> Result<Settings, String> {
        let mut settings = self.original.clone();
        match (
            &mut settings.execution,
            &draft.model_alias,
            draft.managed_omlx,
        ) {
            (ExecutionSettings::ExternalQwen(external), Some(alias), None) => {
                external.model.clone_from(alias);
            }
            (ExecutionSettings::ManagedOmlx(managed), Some(model), Some(preferences)) => {
                if preferences.instances != managed.instances {
                    let limit = self
                        .max_instances
                        .ok_or("Could not determine the RAM limit for separate model instances.")?;
                    if preferences.instances.get() > limit {
                        return Err(format!(
                            "This Mac supports at most {limit} separate model instances."
                        ));
                    }
                }
                managed.model.clone_from(model);
                managed.instances = preferences.instances;
                managed.idle_timeout_seconds = preferences.idle_timeout_seconds;
            }
            (ExecutionSettings::JournalOnly, None, None) => {}
            _ => return Err("Model settings must match the configured inference backend.".into()),
        }
        if let Some(enabled) = draft.lightpanda {
            if settings.lightpanda_executable.is_none() {
                return Err("Configure the Lightpanda executable before enabling it.".into());
            }
            settings.lightpanda = enabled;
        }
        settings.system_prompt.clone_from(&draft.system_prompt);
        settings.skills.codex = draft.codex_skills;
        settings.skills.claude = draft.claude_skills;
        settings
            .skills
            .additional_dirs
            .clone_from(&draft.additional_skill_dirs);
        settings.validate().map_err(|error| error.to_string())?;
        Ok(settings)
    }

    async fn apply(&self, snapshot: &SettingsSnapshot) -> Applied {
        let (message, profile) = match self.activate(snapshot).await {
            Ok(Activation::Applied(profile)) => ("Shared settings applied.".into(), profile),
            Ok(Activation::ForegroundRestartRequired) => (
                "Settings saved. Restart the foreground daemon to apply them.".into(),
                None,
            ),
            Err(error) => (
                format!("Settings saved. Application pending. {error}"),
                None,
            ),
        };
        Applied { message, profile }
    }

    async fn activate(&self, snapshot: &SettingsSnapshot) -> Result<Activation, String> {
        let (mut client, status) = connect(&self.paths).await?;
        if !self.is_applied(&status, &snapshot.stamp)? {
            let mode = if status.identity.service_id.is_some() {
                CredentialMode::Service
            } else {
                CredentialMode::Foreground
            };
            if mode == CredentialMode::Service
                || matches!(
                    &snapshot.settings.execution,
                    ExecutionSettings::ManagedOmlx(_)
                )
            {
                crate::daemon_cli::prepare_execution(
                    &self.paths,
                    &snapshot.settings,
                    status.identity.executable.clone(),
                    mode,
                )
                .map_err(|error| error.to_string())?;
            }
            if mode == CredentialMode::Foreground {
                return Ok(Activation::ForegroundRestartRequired);
            }
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or_else(|| "HOME is unset.".to_owned())?;
            let spec =
                ServiceSpec::for_current_user(self.paths.clone(), status.identity.executable, home)
                    .map_err(|error| error.to_string())?;
            ServiceManager::new(spec, Arc::new(SystemCommandRunner))
                .map_err(|error| error.to_string())?
                .restart(false)
                .await
                .map_err(|error| error.to_string())?;
            let status;
            (client, status) = connect(&self.paths).await?;
            if !self.is_applied(&status, &snapshot.stamp)? {
                return Err("The active daemon has a different settings revision.".into());
            }
        }
        let request = client.request(ClientAction::GetDisplayProfile);
        let profile = match tokio::time::timeout(Duration::from_secs(2), request).await {
            Ok(Ok(ServerResult::DisplayProfile(profile))) => profile,
            _ => None,
        };
        Ok(Activation::Applied(profile))
    }

    fn is_applied(&self, status: &LifecycleStatus, stamp: &SettingsStamp) -> Result<bool, String> {
        let applied = self
            .store
            .load_applied(&self.paths.state)
            .map_err(|error| error.to_string())?;
        Ok(applied.is_some_and(|record: AppliedSettings| {
            record.captured.as_ref() == Some(stamp)
                && !record.has_overrides
                && record.daemon == status.identity
                && status.admission_open
        }))
    }
}

enum Activation {
    ForegroundRestartRequired,
    Applied(Option<DisplayProfile>),
}

async fn connect(paths: &RuntimePaths) -> Result<(Client, LifecycleStatus), String> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut client = Client::connect(paths).await?;
        let status = lifecycle_status(&mut client).await?;
        Ok::<_, quip_runtime::RuntimeError>((client, status))
    })
    .await
    .map_err(|_| "Daemon connection timed out.".to_owned())?
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_runtime::{AuthReference, ExternalQwenSettings, ManagedOmlxSettings, ServeOptions};
    use std::num::NonZeroU32;

    #[tokio::test]
    async fn browser_only_edit_saves_without_service_restart() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        store
            .initialize(Settings {
                lightpanda_executable: Some("/bin/true".into()),
                ..Settings::default()
            })
            .unwrap();
        let Snapshot {
            mut draft, session, ..
        } = SettingsSource.open(&paths).unwrap();
        assert_eq!(draft.lightpanda, Some(true));
        draft.lightpanda = Some(false);
        let result = session.save(Some(draft)).await.unwrap();
        assert_eq!(result.message, "Lightpanda setting saved.");
        let saved = store.load().unwrap().settings;
        assert!(!saved.lightpanda);
        assert_eq!(saved.lightpanda_executable, Some("/bin/true".into()));
    }

    #[tokio::test]
    async fn interactive_save_preserves_other_settings_and_detects_a_conflict() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let mut settings = Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                auth: Some(AuthReference::File {
                    path: root.path().join("credential"),
                }),
                ..ExternalQwenSettings::default()
            }),
            ..Settings::default()
        };
        settings.skills.disabled_skills = vec!["example".into()];
        settings.skills.claude_plugins = false;
        store.initialize(settings.clone()).unwrap();

        let mut first = SettingsSource.open(&paths).unwrap();
        let stale = SettingsSource.open(&paths).unwrap();
        assert_eq!(first.models.len(), 2);
        assert!(first.draft.managed_omlx.is_none());
        assert!(first.max_instances.is_none());
        first.draft.system_prompt = "Preserve the formatter's output.".into();
        first.draft.codex_skills = false;
        first.session.save(Some(first.draft.clone())).await.unwrap();
        let stored = store.load().unwrap();
        assert_eq!(stored.settings.system_prompt, first.draft.system_prompt);
        assert!(!stored.settings.skills.codex);
        assert_eq!(stored.settings.skills.disabled_skills, ["example"]);
        assert!(!stored.settings.skills.claude_plugins);
        assert_eq!(stored.settings.execution, settings.execution);
        let error = stale.session.save(None).await.err().unwrap();
        assert_eq!(error, SettingsError::Conflict.to_string());
    }

    #[test]
    fn managed_draft_validates_capacity_without_mutating_service_configuration() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let mut managed = ManagedOmlxSettings::new(root.path().join("python"));
        managed.port = std::num::NonZeroU16::new(41721);
        managed.max_active_runs = 7;
        let original = Settings {
            execution: ExecutionSettings::ManagedOmlx(managed.clone()),
            ..Settings::default()
        };
        let store = SettingsStore::open(&paths.config).unwrap();
        let session = EditSession {
            paths,
            store,
            original,
            stamp: None,
            max_instances: Some(2),
        };
        let mut draft = Draft {
            model_alias: Some("qwen4-standard".into()),
            managed_omlx: Some(ManagedOmlxDraft {
                instances: NonZeroU32::new(3).unwrap(),
                idle_timeout_seconds: 60,
            }),
            ..Draft::default()
        };
        assert!(session.validate(&draft).unwrap_err().contains("at most 2"));
        let preferences = draft.managed_omlx.as_mut().unwrap();
        preferences.instances = NonZeroU32::new(2).unwrap();
        preferences.idle_timeout_seconds = 59;
        assert!(session.validate(&draft).unwrap_err().contains("60"));
        draft.managed_omlx.as_mut().unwrap().idle_timeout_seconds = 0;
        let candidate = session.candidate(&draft).unwrap();
        managed.instances = NonZeroU32::new(2).unwrap();
        managed.model = "qwen4-standard".into();
        managed.idle_timeout_seconds = 0;
        assert_eq!(candidate.execution, ExecutionSettings::ManagedOmlx(managed));
    }

    #[tokio::test]
    async fn unverified_model_switch_preserves_the_saved_draft_without_restart() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let managed = ManagedOmlxSettings::new(std::env::current_exe().unwrap());
        store
            .initialize(Settings {
                execution: ExecutionSettings::ManagedOmlx(managed),
                ..Settings::default()
            })
            .unwrap();

        let (ready, listening) = tokio::sync::oneshot::channel();
        let (stop, shutdown) = tokio::sync::oneshot::channel();
        let daemon = tokio::spawn(quip_runtime::serve_with_options(
            paths.clone(),
            ServeOptions {
                on_ready: Some(Box::new(move |identity| {
                    let _ = ready.send(identity.instance_id);
                    Ok(())
                })),
                ..ServeOptions::default()
            },
            async move {
                let _ = shutdown.await;
            },
        ));
        let instance = tokio::time::timeout(Duration::from_secs(5), listening)
            .await
            .unwrap()
            .unwrap();
        let mut edit = SettingsSource.open(&paths).unwrap();
        assert!(edit.draft.managed_omlx.is_some());
        edit.draft.model_alias = Some("qwen4-standard".into());
        let outcome = edit.session.save(Some(edit.draft)).await.unwrap();
        assert!(
            outcome
                .message
                .starts_with("Settings saved. Application pending.")
        );
        assert!(outcome.profile.is_none());
        let refreshed = SettingsSource.open(&paths).unwrap();
        assert_eq!(
            refreshed.draft.model_alias.as_deref(),
            Some("qwen4-standard")
        );
        assert_eq!(
            connect(&paths).await.unwrap().1.identity.instance_id,
            instance
        );
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), daemon)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
