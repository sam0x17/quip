//! The settings editor writes the changes the daemon reads after it starts,
//! such as the agent permissions, before the changes that need a restart,
//! and says what applied and what waits.

use super::*;
use quip_runtime::{ExternalQwenSettings, ManagedOmlxSettings, ServeOptions};
use quip_types::AgentPermissions;
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt, path::Path};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

const NO_SHELL: AgentPermissions = AgentPermissions {
    shell: false,
    ..AgentPermissions::FULL
};

fn paths(root: &Path) -> RuntimePaths {
    RuntimePaths::new(root.join("state"), root.join("config")).unwrap()
}

fn managed(permissions: AgentPermissions) -> Settings {
    let mut settings = Settings {
        execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new(
            "/fixture/python".into(),
        )),
        lightpanda_executable: Some("/bin/true".into()),
        ..Settings::default()
    };
    settings.agents.permissions = permissions;
    settings
}

/// [`managed`] on Linux's managed llama.cpp.
fn managed_llama(permissions: AgentPermissions) -> Settings {
    Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
        ..managed(permissions)
    }
}

/// A backend this build cannot run. Its default still goes through
/// activation, so a scripted refusal can exercise the retry path.
fn foreign_managed(permissions: AgentPermissions) -> Settings {
    if cfg!(target_os = "linux") {
        managed(permissions)
    } else {
        managed_llama(permissions)
    }
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
fn native_managed(permissions: AgentPermissions) -> Settings {
    if cfg!(target_os = "linux") {
        managed_llama(permissions)
    } else {
        managed(permissions)
    }
}

fn external(model: &str, endpoint: String) -> Settings {
    Settings {
        execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            model: model.into(),
            endpoint,
            context_tokens: 65_536,
            output_tokens: 4096,
            ..ExternalQwenSettings::default()
        }),
        ..Settings::default()
    }
}

/// An editor session over the saved settings, with its draft.
fn session(paths: &RuntimePaths) -> (EditSession, Draft) {
    let store = SettingsStore::open(&paths.config).unwrap();
    let saved = store.load().unwrap();
    let opened = draft(&saved.settings);
    let session = EditSession::new(
        paths.clone(),
        store,
        Some(saved.stamp),
        saved.settings,
        Some(2),
    );
    (session, opened)
}

/// What a scripted rest saw: the session's baseline when it ran and the
/// settings it was asked to save.
type Seen = Arc<Mutex<Vec<((Option<SettingsStamp>, Settings), Option<Settings>)>>>;

/// Saves `draft` with a rest that records its call and answers `answer`, as
/// a service manager would for a managed daemon.
async fn save_scripted(
    session: &EditSession,
    draft: &Draft,
    seen: &Seen,
    answer: Result<Rest, Unapplied>,
) -> Result<Applied, String> {
    let control = SaveControl::new().0;
    let candidate = session.candidate(draft)?;
    let seen = Arc::clone(seen);
    session
        .save_candidate(Some(candidate), &control, move |session, settings, _| {
            seen.lock().unwrap().push((session.baseline(), settings));
            Box::pin(async move { answer.map(|outcome| (outcome, None)) })
        })
        .await
        .map(|(applied, _)| applied)
}

fn planned_mac() -> Settings {
    let mut original = managed(AgentPermissions::FULL);
    original.capacity.auto_probe = quip_types::AutoProbe::Prompt;
    original.capacity.plan = Some(quip_runtime::capacity::elastic::CapacityPlanSettings::rows(
        4, 131_072,
    ));
    original
}

#[tokio::test]
async fn only_confirmed_automatic_removes_the_saved_plan_and_keeps_other_limits() {
    let root = tempfile::tempdir().unwrap();
    let paths = paths(root.path());
    let store = SettingsStore::open(&paths.config).unwrap();
    let initial = store.initialize(planned_mac()).unwrap();
    let (session, mut edited) = session(&paths);
    assert_eq!(
        edited.fixed_rows,
        Some(FixedRows {
            requests: 4,
            window_tokens: 131_072,
            remove: false,
        })
    );
    let mut unrelated = edited.clone();
    unrelated
        .managed_omlx
        .as_mut()
        .unwrap()
        .idle_timeout_seconds = 600;
    assert_eq!(
        session.candidate(&unrelated).unwrap().capacity,
        initial.settings.capacity
    );
    let mut manual = edited.clone();
    manual.managed_omlx.as_mut().unwrap().automatic = false;
    assert!(session.validate(&manual).is_err());
    let mut stale = edited.clone();
    let plan = stale.fixed_rows.as_mut().unwrap();
    plan.requests = 2;
    plan.remove = true;
    assert!(session.validate(&stale).unwrap_err().contains("changed"));

    edited.fixed_rows.as_mut().unwrap().remove = true;
    let seen = Seen::default();
    let applied = save_scripted(&session, &edited, &seen, Err(Unapplied::Busy))
        .await
        .unwrap();
    assert!(applied.message.contains("next engine launch"));
    assert!(seen.lock().unwrap().is_empty());
    let saved = store.load().unwrap();
    assert!(saved.settings.capacity.plan.is_none());
    assert!(!saved.toml.contains("capacity.plan"));
    assert_eq!(
        saved.settings.capacity.auto_probe,
        quip_types::AutoProbe::Prompt
    );
    assert_eq!(saved.settings.execution, initial.settings.execution);
}

#[tokio::test]
async fn a_concurrent_plan_change_needs_another_review() {
    let root = tempfile::tempdir().unwrap();
    let paths = paths(root.path());
    let store = SettingsStore::open(&paths.config).unwrap();
    let initial = store.initialize(planned_mac()).unwrap();
    let (session, mut edited) = session(&paths);
    edited.fixed_rows.as_mut().unwrap().remove = true;
    let mut concurrent = initial.settings;
    concurrent.capacity.plan.as_mut().unwrap().window_tokens = Some(65_536);
    let updated = store.update(&initial.stamp, concurrent).unwrap();
    let seen = Seen::default();
    let error = save_scripted(&session, &edited, &seen, Err(Unapplied::Busy))
        .await
        .err()
        .unwrap();
    assert_eq!(error, SettingsError::Conflict.to_string());
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(store.load().unwrap().stamp, updated.stamp);
}

#[tokio::test]
async fn a_busy_restart_keeps_the_plan_even_when_a_live_edit_succeeds() {
    for ssd in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store.initialize(planned_mac()).unwrap();
        let (session, mut edited) = session(&paths);
        edited.auto_update = !edited.auto_update;
        edited.fixed_rows.as_mut().unwrap().remove = true;
        let mac = edited.managed_omlx.as_mut().unwrap();
        if ssd {
            mac.memory = MemoryMode::SsdPle;
        } else {
            mac.automatic = false;
            mac.instances = std::num::NonZeroU32::new(2).unwrap();
        }
        let seen = Seen::default();
        let applied = save_scripted(&session, &edited, &seen, Err(Unapplied::Busy))
            .await
            .unwrap();
        let saved = store.load().unwrap();
        assert_eq!(saved.settings.capacity, initial.settings.capacity);
        assert_eq!(saved.settings.execution, initial.settings.execution);
        assert_eq!(saved.settings.auto_update, edited.auto_update);
        assert!(applied.retry.unwrap() == draft(&saved.settings));
        let seen = seen.lock().unwrap();
        let [(_, Some(pending))] = seen.as_slice() else {
            panic!("expected one activation");
        };
        assert!(pending.capacity.plan.is_none());
        assert_eq!(
            pending.capacity.auto_probe,
            initial.settings.capacity.auto_probe
        );
        let ExecutionSettings::ManagedOmlx(mac) = &pending.execution else {
            panic!("expected managed oMLX");
        };
        assert_eq!(mac.qwen4_ple_ssd_offload, ssd);
        assert_eq!(mac.instances.map(|n| n.get()), (!ssd).then_some(2));
    }
}

#[tokio::test]
async fn a_refused_restart_after_a_live_write_returns_the_merged_revision() {
    let root = tempfile::tempdir().unwrap();
    let paths = paths(&root.path().canonicalize().unwrap());
    let store = SettingsStore::open(&paths.config).unwrap();
    let initial = store.initialize(managed(AgentPermissions::FULL)).unwrap();
    let (session, mut edited) = session(&paths);
    edited.auto_update = !edited.auto_update;
    let mut concurrent = initial.settings.clone();
    concurrent.agents.permissions = AgentPermissions::RESEARCH;
    store.update(&initial.stamp, concurrent).unwrap();

    let candidate = session.candidate(&edited).unwrap();
    let (saved, partial) = session
        .save_live(&initial.settings, &candidate)
        .await
        .unwrap();
    assert!(partial.is_none());
    for error in [
        Unapplied::Staging,
        Unapplied::Busy,
        Unapplied::Failed("Conflict".into()),
    ] {
        let (outcome, stamp) = live::after_live(&saved, Err(error));
        assert!(
            stamp.is_none(),
            "a refused activation cannot authorize a probe"
        );
        let retry = outcome.retry.expect("merged revision");
        assert_eq!(retry.auto_update, edited.auto_update);
        assert_eq!(retry.agents.permissions, AgentPermissions::RESEARCH);
        assert_eq!(
            session.candidate(&retry).unwrap().agents.permissions,
            AgentPermissions::RESEARCH
        );
    }
    let (outcome, stamp) = live::after_live(
        &saved,
        Ok((Rest::Applied(None, None), Some(saved.stamp.clone()))),
    );
    assert!(outcome.retry.is_none());
    assert_eq!(stamp, Some(saved.stamp));
}

/// T17. The model change waits for a busy daemon; the permissions do not.
#[tokio::test]
async fn permissions_and_a_model_on_a_busy_managed_daemon_save_the_permissions_and_retry_the_model()
{
    let root = tempfile::tempdir().unwrap();
    let paths = paths(root.path());
    let store = SettingsStore::open(&paths.config).unwrap();
    let initial = store
        .initialize(foreign_managed(AgentPermissions::RESEARCH))
        .unwrap();
    let (session, mut edited) = session(&paths);
    edited.agents.permissions = AgentPermissions::FULL;
    edited.model_alias = Some("qwen4-standard".into());
    let seen = Seen::default();

    let applied = save_scripted(&session, &edited, &seen, Err(Unapplied::Busy))
        .await
        .unwrap();
    assert_eq!(
        applied.message,
        "Agent permissions applied. The model change was not applied because the daemon is busy. Retry Save and apply after the current work finishes."
    );
    let saved = store.load().unwrap();
    assert_eq!(saved.settings.agents.permissions, AgentPermissions::FULL);
    assert_eq!(saved.settings.execution, initial.settings.execution);
    assert_eq!(saved.settings.revision, initial.settings.revision + 1);
    // The editor stays open and counts the permissions as saved.
    let retry = applied.retry.expect("the editor stays open for a retry");
    assert!(retry == draft(&saved.settings));
    assert!(retry.agents == edited.agents && retry.model_alias != edited.model_alias);
    {
        let seen = seen.lock().unwrap();
        let [((stamp, baseline), Some(settings))] = seen.as_slice() else {
            panic!("expected one call of the rest");
        };
        assert_eq!(
            stamp.as_ref(),
            Some(&saved.stamp),
            "written before the rest"
        );
        assert_eq!(*baseline, saved.settings);
        assert_eq!(settings.agents.permissions, AgentPermissions::FULL);
        assert_eq!(settings.execution.managed_model(), Some("qwen4-standard"));
    }

    // Saving the same draft again sends only the model.
    seen.lock().unwrap().clear();
    let applied = save_scripted(&session, &edited, &seen, Ok(Rest::Applied(None, None)))
        .await
        .unwrap();
    assert_eq!(applied.message, "Shared settings applied.");
    assert!(applied.retry.is_none());
    assert_eq!(
        store.load().unwrap().stamp,
        saved.stamp,
        "no second live write"
    );
    let seen = seen.lock().unwrap();
    let [((stamp, baseline), Some(settings))] = seen.as_slice() else {
        panic!("expected one call of the rest");
    };
    assert_eq!(stamp.as_ref(), Some(&saved.stamp));
    assert_eq!(
        Settings {
            execution: baseline.execution.clone(),
            ..settings.clone()
        },
        *baseline,
        "only the model is left"
    );
}

/// The verified default can change alongside permissions while the
/// service is busy. Neither change needs a restart.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
#[tokio::test]
async fn a_managed_default_model_saves_live_without_a_restart() {
    for (permissions, message) in [
        (
            AgentPermissions::RESEARCH,
            "Settings saved. New turns use them. A chat without a model of its own moves to the \
             new default once the engine serves it; a chat that chose a model keeps it.",
        ),
        (
            AgentPermissions::FULL,
            "Settings saved. Agent permissions apply at the next tool call; new turns use the \
             other changes. A chat without a model of its own moves to the new default once the \
             engine serves it; a chat that chose a model keeps it.",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(&root.path().canonicalize().unwrap());
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store
            .initialize(native_managed(AgentPermissions::RESEARCH))
            .unwrap();
        let daemon = Daemon::start(&paths, &store, Daemon::SERVICE).await;
        let (_, before) = connect(&paths).await.unwrap();
        let (mut session, mut edited) = session(&paths);
        let model = "qwen4-standard";
        let dir = initial
            .settings
            .model_storage
            .destination(&paths.config, model)
            .unwrap();
        crate::model_cli::platform_weights::sparse_verified_fixture(&paths.config, model, &dir);
        session.machine = Arc::new(BusyService {
            store: store.clone(),
            activations: Mutex::default(),
        });
        edited.agents.permissions = permissions;
        edited.model_alias = Some("qwen4-standard".into());
        let seen = Seen::default();
        let applied = save_scripted(&session, &edited, &seen, Err(Unapplied::Busy))
            .await
            .unwrap();
        assert_eq!(applied.message, message);
        assert!(applied.retry.is_none());
        assert!(seen.lock().unwrap().is_empty(), "no rest, so no restart");
        let saved = store.load().unwrap();
        assert_eq!(
            saved.settings.execution.managed_model(),
            Some("qwen4-standard")
        );
        assert_eq!(saved.settings.agents.permissions, permissions);
        assert_eq!(saved.settings.revision, initial.settings.revision + 1);
        let (_, after) = connect(&paths).await.unwrap();
        assert_eq!(after.identity, before.identity);
        assert!(after.settings.unwrap().restart_pending.is_empty());
        daemon.stop().await;
    }
}

/// A service that refuses to stop its daemon, as one with running work
/// does. It checks the revision it is asked to replace as the service's
/// own activation does before it stops anything. Only the tests of the
/// platforms with a managed engine use it.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
struct BusyService {
    store: SettingsStore,
    activations: Mutex<Vec<(SettingsStamp, Settings)>>,
}

#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
impl super::machine::Machine for BusyService {
    fn check_model(&self, config: &Path, desired: &Settings, model: &str) -> Result<(), String> {
        assert!(matches!(self.store.lock_model_download(model),
            Err(SettingsError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock));
        let directory = desired.model_storage.destination(config, model).unwrap();
        crate::model_cli::platform_weights::verified_model_path(config, model, &directory)
            .map(|_| ())
            .map_err(|_| "Missing model in the selected directory.".to_owned())
    }

    fn ready<'a>(
        &'a self,
        _: &'a EditSession,
        _: &'a SettingsSnapshot,
        desired: Settings,
        _: &'a str,
        _: &'a LifecycleStatus,
        _: &'a SaveControl,
    ) -> super::machine::MachineFuture<'a, Result<Settings, Unapplied>> {
        // The model files are taken as verified.
        Box::pin(async { Ok(desired) })
    }

    fn activate<'a>(
        &'a self,
        _: &'a EditSession,
        expected: &'a SettingsStamp,
        desired: Settings,
        _: &'a quip_types::DaemonIdentity,
    ) -> super::machine::MachineFuture<
        'a,
        Result<quip_runtime::service::ServiceResult<quip_runtime::service::ServiceStatus>, String>,
    > {
        Box::pin(async move {
            self.activations
                .lock()
                .unwrap()
                .push((expected.clone(), desired));
            if self.store.load().unwrap().stamp != *expected {
                return Ok(Err(quip_runtime::service::ServiceError::Invalid(
                    SettingsError::Conflict.to_string(),
                )));
            }
            Ok(Err(quip_runtime::service::ServiceError::Busy(
                "the daemon has running work".into(),
            )))
        })
    }
}

/// Exercise the native Mac live path directly on both test platforms.
/// Automatic removes a plan without changing any execution fields.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
#[tokio::test]
async fn a_refused_model_change_keeps_its_plan_and_saves_independent_permissions() {
    for (locked, permissions) in [(true, false), (false, false), (true, true), (false, true)] {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(&root.path().canonicalize().unwrap());
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store.initialize(planned_mac()).unwrap();
        let (mut session, mut edited) = session(&paths);
        session.machine = Arc::new(BusyService {
            store: store.clone(),
            activations: Mutex::default(),
        });
        let model = "qwen4-standard";
        let _download = locked.then(|| store.lock_model_download(model).unwrap());
        edited.model_alias = Some(model.into());
        edited.fixed_rows.as_mut().unwrap().remove = true;
        if permissions {
            edited.agents.permissions = NO_SHELL;
        }
        let desired = session.candidate(&edited).unwrap();
        assert!(desired.capacity.plan.is_none());
        let result = session.save_live(&initial.settings, &desired).await;
        let saved = store.load().unwrap();
        let reason = if locked {
            "model download"
        } else {
            "Missing model"
        };
        if permissions {
            let (_, Some(partial)) = result.unwrap() else {
                panic!("expected a partial save");
            };
            assert!(partial.message.contains(reason));
            assert!(partial.retry.unwrap() == draft(&saved.settings));
            assert_eq!(saved.settings.agents.permissions, NO_SHELL);
        } else {
            assert!(matches!(result, Err(error) if error.contains(reason)));
            assert_eq!(saved.stamp, initial.stamp);
        }
        assert_eq!(saved.settings.execution, initial.settings.execution);
        assert_eq!(saved.settings.capacity, initial.settings.capacity);
    }
}

/// Exercise the live writer with a concurrent change of model storage.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
#[tokio::test]
async fn a_live_default_rechecks_the_merged_destination_and_keeps_permissions_on_refusal() {
    for (move_store, permissions) in [(true, false), (false, false), (true, true), (false, true)] {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(&root.path().canonicalize().unwrap());
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store
            .initialize(native_managed(AgentPermissions::RESEARCH))
            .unwrap();
        let id = "qwen4-standard";
        let dir = initial
            .settings
            .model_storage
            .destination(&paths.config, id)
            .unwrap();
        crate::model_cli::platform_weights::sparse_verified_fixture(&paths.config, id, &dir);
        let (mut session, mut edited) = session(&paths);
        session.machine = Arc::new(BusyService {
            store: store.clone(),
            activations: Mutex::default(),
        });
        edited.model_alias = Some(id.into());
        if permissions {
            edited.agents.permissions = AgentPermissions::FULL;
        }
        let desired = session.candidate(&edited).unwrap();
        let mut changed = initial.settings.clone();
        if move_store {
            changed.model_storage.locations.insert(
                id.into(),
                root.path().canonicalize().unwrap().join("relocated"),
            );
            store.update(&initial.stamp, changed.clone()).unwrap();
        } else {
            std::fs::rename(&dir, dir.with_file_name("removed")).unwrap();
        }
        let result = session.save_live(&initial.settings, &desired).await;
        if permissions {
            let (_, Some(partial)) = result.unwrap() else {
                panic!("expected a partial save")
            };
            assert!(partial.message.contains("Missing model"));
            assert!(partial.retry.is_some());
        } else {
            assert!(matches!(result, Err(why) if why.contains("Missing model")));
        }
        let saved = store.load().unwrap().settings;
        assert!(saved.model_storage == changed.model_storage);
        assert_eq!(saved.execution, initial.settings.execution);
        assert_eq!(saved.agents.permissions, desired.agents.permissions);
    }
}

/// T17 through the managed save: the live write comes first, the managed
/// save then checks and activates exactly the revision it left, and a
/// service that refuses to stop leaves it in place for the retry.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
#[tokio::test]
async fn a_busy_managed_service_keeps_the_permissions_and_retries_the_timeout_on_their_revision() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = paths(root.path());
    let store = SettingsStore::open(&paths.config).unwrap();
    let execution = if cfg!(target_os = "linux") {
        ExecutionSettings::ManagedLlamaCpp(Default::default())
    } else {
        ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new(std::env::current_exe().unwrap()))
    };
    let mut initial = Settings {
        execution,
        ..Settings::default()
    };
    initial.agents.permissions = AgentPermissions::RESEARCH;
    let initial = store.initialize(initial).unwrap();
    let daemon = Daemon::start(&paths, &store, Daemon::SERVICE).await;
    let service = Arc::new(BusyService {
        store: store.clone(),
        activations: Mutex::default(),
    });
    let (opened, mut edited) = session(&paths);
    let session = Arc::new(EditSession {
        machine: Arc::clone(&service) as Arc<dyn super::machine::Machine>,
        ..opened
    });
    edited.agents.permissions = NO_SHELL;
    edited.managed_omlx.as_mut().unwrap().idle_timeout_seconds = 60;

    let applied = Arc::clone(&session)
        .save(Some(edited.clone()))
        .await
        .unwrap();
    assert_eq!(
        applied.message,
        "Agent permissions applied. The other changes were not applied because the daemon is busy. Retry Save and apply after the current work finishes."
    );
    let saved = store.load().unwrap();
    assert_eq!(saved.settings.agents.permissions, NO_SHELL);
    assert_eq!(saved.settings.execution, initial.settings.execution);
    assert_eq!(saved.settings.revision, initial.settings.revision + 1);
    assert!(applied.retry.unwrap() == draft(&saved.settings));
    {
        let activations = service.activations.lock().unwrap();
        let [(expected, desired)] = activations.as_slice() else {
            panic!("expected one activation");
        };
        assert_eq!(*expected, saved.stamp, "the revision the live write left");
        assert_eq!(desired.agents.permissions, NO_SHELL);
        assert!(draft(desired) == edited, "the edited draft");
    }

    // The retry activates only the timeout, over the same revision, and
    // writes nothing while the daemon stays busy.
    let error = Arc::clone(&session).save(Some(edited)).await.err().unwrap();
    assert_eq!(
        error,
        "Settings application deferred. Retry after the current work finishes."
    );
    assert_eq!(store.load().unwrap().stamp, saved.stamp);
    {
        let activations = service.activations.lock().unwrap();
        let [_, (expected, desired)] = activations.as_slice() else {
            panic!("expected a second activation");
        };
        assert_eq!(*expected, saved.stamp);
        assert_eq!(
            Settings {
                execution: saved.settings.execution.clone(),
                ..desired.clone()
            },
            saved.settings
        );
    }
    daemon.stop().await;
}

/// T17 through the real managed path: a model download holds its lock, so
/// the model waits and the permissions apply.
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
))]
#[tokio::test]
async fn permissions_apply_while_a_model_download_holds_the_model_change() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = paths(root.path());
    let store = SettingsStore::open(&paths.config).unwrap();
    let execution = if cfg!(target_os = "linux") {
        ExecutionSettings::ManagedLlamaCpp(Default::default())
    } else {
        ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new(std::env::current_exe().unwrap()))
    };
    let initial = store
        .initialize(Settings {
            execution,
            ..Settings::default()
        })
        .unwrap();
    let daemon = Daemon::start(&paths, &store, Daemon::FOREGROUND).await;
    let (_, before) = connect(&paths).await.unwrap();

    let mut panel = SettingsSource.open(&paths).unwrap();
    panel.draft.agents.permissions = NO_SHELL;
    panel
        .draft
        .managed_omlx
        .as_mut()
        .unwrap()
        .idle_timeout_seconds = 60;
    let model = initial
        .settings
        .execution
        .managed_model()
        .unwrap()
        .to_owned();
    let _download = store.lock_model_download(&model).unwrap();
    let applied = panel.session.save(Some(panel.draft)).await.unwrap();
    assert_eq!(
        applied.message,
        "Agent permissions applied. The other changes wait for the running setup or model download. Retry after it finishes."
    );
    let saved = store.load().unwrap().settings;
    assert!(applied.retry.unwrap() == draft(&saved));
    assert_eq!(saved.agents.permissions, NO_SHELL);
    assert_eq!(saved.execution, initial.settings.execution);
    let (_, after) = connect(&paths).await.unwrap();
    assert_eq!(after.identity, before.identity);
    daemon.stop().await;
}

/// T18 and section 7.2. A combined save names the live part that applied
/// and what became of the rest, and stays open only when the rest is unsaved.
#[tokio::test]
async fn combined_saves_name_what_applied_and_what_waits() {
    type Edit = fn(&mut Draft);
    let model: Edit = |draft| draft.model_alias = Some("qwen4-standard".into());
    let cases: [(Edit, Result<Rest, Unapplied>, &str, bool); 11] = [
        (
            model,
            Ok(Rest::ForegroundRestart),
            "Agent permissions applied. Restart the foreground daemon to apply the other changes.",
            false,
        ),
        (
            model,
            Ok(Rest::Pending("Daemon connection timed out.".into())),
            "Agent permissions applied. Other changes pending: Daemon connection timed out.",
            false,
        ),
        (
            model,
            Ok(Rest::Applied(None, None)),
            "Shared settings applied.",
            false,
        ),
        (
            model,
            Err(Unapplied::Staging),
            "Agent permissions applied. The other changes wait for the running setup or model download. Retry after it finishes.",
            true,
        ),
        (
            model,
            Err("Model files need verification.".into()),
            "Agent permissions applied. Other changes not applied: Model files need verification.",
            true,
        ),
        (
            |draft| {
                draft.managed_omlx.as_mut().unwrap().idle_timeout_seconds = 60;
            },
            Err(Unapplied::Busy),
            "Agent permissions applied. The other changes were not applied because the daemon is busy. Retry Save and apply after the current work finishes.",
            true,
        ),
        (
            |draft| {
                draft.model_alias = Some("qwen4-standard".into());
                draft.appearance.expand_tool_output = true;
            },
            Err(Unapplied::Busy),
            "Agent permissions and appearance applied. The model change was not applied because the daemon is busy. Retry Save and apply after the current work finishes.",
            true,
        ),
        (
            |draft| {
                draft.model_alias = Some("qwen4-standard".into());
                draft.auto_retry = false;
            },
            Err(Unapplied::Busy),
            "Agent permissions and retry setting applied. The model change was not applied because the daemon is busy. Retry Save and apply after the current work finishes.",
            true,
        ),
        (
            |draft| {
                draft.model_alias = Some("qwen4-standard".into());
                draft.agents.max_depth = 5u16.try_into().unwrap();
            },
            Ok(Rest::ForegroundRestart),
            "Agent settings applied. Restart the foreground daemon to apply the other changes.",
            false,
        ),
        (
            // No daemon is listening, so the next one reads the prompt
            // when it starts, and it is saved with the permissions.
            |draft| {
                draft.model_alias = Some("qwen4-standard".into());
                draft.system_prompt = "Bundled prompt edit.".into();
            },
            Ok(Rest::ForegroundRestart),
            "Agent permissions and system prompt additions applied. Restart the foreground daemon to apply the other changes.",
            false,
        ),
        (
            |draft| {
                draft.model_alias = Some("qwen4-standard".into());
                draft.appearance.expand_tool_output = true;
                draft.auto_update = false;
            },
            Ok(Rest::ForegroundRestart),
            "Live settings applied. Restart the foreground daemon to apply the other changes.",
            false,
        ),
    ];
    for (edit, answer, message, retry) in cases {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        let store = SettingsStore::open(&paths.config).unwrap();
        let initial = store
            .initialize(foreign_managed(AgentPermissions::RESEARCH))
            .unwrap();
        let (session, mut edited) = session(&paths);
        edited.agents.permissions = AgentPermissions::FULL;
        edit(&mut edited);
        let applied = save_scripted(&session, &edited, &Seen::default(), answer)
            .await
            .unwrap();
        assert_eq!(applied.message, message);
        assert_eq!(applied.retry.is_some(), retry, "{message}");
        let saved = store.load().unwrap().settings;
        assert_eq!(saved.agents.permissions, AgentPermissions::FULL);
        assert_eq!(saved.execution, initial.settings.execution);
    }
}

/// Section 7.2. A save of live settings alone says when the permissions
/// apply and, after a narrowing, that running commands go on.
#[tokio::test]
async fn live_saves_say_when_the_permissions_apply() {
    type Edit = fn(&mut Draft);
    let cases: [(AgentPermissions, Edit, &str); 11] = [
        (
            AgentPermissions::RESEARCH,
            |draft| draft.agents.permissions = AgentPermissions::FULL,
            "Agent permissions saved. They apply at the next tool call, including in running chats.",
        ),
        (
            AgentPermissions::FULL,
            |draft| draft.agents.permissions = NO_SHELL,
            "Agent permissions saved. They apply at the next tool call. Commands already running are not stopped.",
        ),
        (
            AgentPermissions::FULL,
            |draft| {
                draft.agents.permissions = AgentPermissions::RESEARCH;
                draft.agents.max_fan_out = 8u16.try_into().unwrap();
            },
            "Agent settings saved. Permissions apply at the next tool call. Commands already running are not stopped.",
        ),
        (
            AgentPermissions::RESEARCH,
            |draft| {
                draft.agents.permissions = AgentPermissions::FULL;
                draft.appearance.expand_tool_output = true;
            },
            "Settings saved. Agent permissions apply at the next tool call, including in running chats.",
        ),
        // No daemon is listening, so the next one reads the prompt.
        (
            AgentPermissions::RESEARCH,
            |draft| {
                draft.agents.permissions = AgentPermissions::FULL;
                draft.system_prompt = "Bundled prompt edit.".into();
            },
            "Settings saved. Agent permissions apply at the next tool call; new turns use the other changes.",
        ),
        (
            AgentPermissions::FULL,
            |draft| {
                draft.agents.permissions = NO_SHELL;
                draft.codex_skills = false;
            },
            "Settings saved. Agent permissions apply at the next tool call; new turns use the other changes. Commands already running are not stopped.",
        ),
        (
            AgentPermissions::FULL,
            |draft| draft.agents.max_depth = 5u16.try_into().unwrap(),
            "Agent settings saved.",
        ),
        (
            AgentPermissions::FULL,
            |draft| draft.appearance.expand_tool_output = true,
            "Appearance saved.",
        ),
        (
            AgentPermissions::FULL,
            |draft| draft.auto_retry = false,
            "Retry setting saved.",
        ),
        (
            AgentPermissions::FULL,
            |draft| {
                draft.auto_retry = false;
                draft.auto_update = false;
            },
            "Settings saved. Automatic updates are off. Run quip update to check manually.",
        ),
        (
            AgentPermissions::FULL,
            |draft| {
                draft.appearance.expand_tool_output = true;
                draft.auto_update = false;
            },
            "Settings saved. Automatic updates are off. Run quip update to check manually.",
        ),
    ];
    for (initial, edit, message) in cases {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        let store = SettingsStore::open(&paths.config).unwrap();
        let mut settings = Settings::default();
        settings.agents.permissions = initial;
        store.initialize(settings).unwrap();
        let mut panel = SettingsSource.open(&paths).unwrap();
        edit(&mut panel.draft);
        let applied = panel.session.save(Some(panel.draft.clone())).await.unwrap();
        assert_eq!(applied.message, message);
        assert!(applied.retry.is_none());
        let saved = store.load().unwrap().settings;
        assert_eq!(saved.agents, panel.draft.agents);
        assert_eq!(saved.system_prompt, panel.draft.system_prompt);
    }
}

/// A save of only the retry checkbox writes `[retry]` at once and never
/// reaches the restart that a managed engine's other settings need.
#[tokio::test]
async fn a_retry_save_on_a_managed_engine_restarts_nothing() {
    let root = tempfile::tempdir().unwrap();
    let paths = paths(root.path());
    let store = SettingsStore::open(&paths.config).unwrap();
    let initial = store.initialize(managed(AgentPermissions::FULL)).unwrap();
    let (session, mut edited) = session(&paths);
    assert!(edited.auto_retry);
    edited.auto_retry = false;
    let seen = Seen::default();
    let applied = save_scripted(&session, &edited, &seen, Err(Unapplied::Busy))
        .await
        .unwrap();
    assert_eq!(applied.message, "Retry setting saved.");
    assert!(applied.retry.is_none());
    assert!(seen.lock().unwrap().is_empty(), "the rest ran");
    let saved = store.load().unwrap();
    assert!(!saved.settings.retry.enabled);
    assert_eq!(saved.settings.execution, initial.settings.execution);
    assert_eq!(saved.settings.revision, initial.settings.revision + 1);
}

/// A permission save keeps a change another writer saved since the editor
/// opened, so a save that waited for an activation's settings lock lands
/// on what the activation left. A change to the same setting still
/// conflicts.
#[tokio::test]
async fn a_permission_save_keeps_changes_saved_elsewhere_since_the_editor_opened() {
    let root = tempfile::tempdir().unwrap();
    let paths = paths(root.path());
    let store = SettingsStore::open(&paths.config).unwrap();
    let mut initial = Settings::default();
    initial.agents.permissions = AgentPermissions::RESEARCH;
    store.initialize(initial).unwrap();
    let mut panel = SettingsSource.open(&paths).unwrap();
    let mut stale = SettingsSource.open(&paths).unwrap();

    let current = store.load().unwrap();
    let mut elsewhere = current.settings.clone();
    elsewhere.system_prompt = "Saved by an activation.".into();
    store.update(&current.stamp, elsewhere).unwrap();
    panel.draft.agents.permissions = AgentPermissions::FULL;
    panel.session.save(Some(panel.draft)).await.unwrap();
    let saved = store.load().unwrap().settings;
    assert_eq!(saved.agents.permissions, AgentPermissions::FULL);
    assert_eq!(saved.system_prompt, "Saved by an activation.");

    stale.draft.agents.permissions = NO_SHELL;
    assert_eq!(
        stale.session.save(Some(stale.draft)).await.err().unwrap(),
        SettingsError::Conflict.to_string()
    );
    assert_eq!(store.load().unwrap().settings, saved);
}

/// T18. Without a daemon, a non-managed save keeps the model pending; a
/// managed one cannot activate it and keeps the editor open. Either way the
/// permissions are saved, and a daemon reads them at its next check.
#[tokio::test]
async fn a_combined_save_without_a_daemon_saves_the_permissions_and_names_the_rest() {
    #[derive(PartialEq)]
    enum Backend {
        External,
        Llama,
        Omlx,
    }
    for backend in [Backend::External, Backend::Llama, Backend::Omlx] {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths = paths(root.path());
        let store = SettingsStore::open(&paths.config).unwrap();
        let mut initial = match backend {
            Backend::Llama => managed_llama(AgentPermissions::RESEARCH),
            Backend::Omlx => managed(AgentPermissions::RESEARCH),
            Backend::External => external(
                "fixture-qwen",
                "http://127.0.0.1:9/v1/chat/completions".into(),
            ),
        };
        initial.agents.permissions = AgentPermissions::RESEARCH;
        store.initialize(initial).unwrap();
        let mut panel = SettingsSource.open(&paths).unwrap();
        panel.draft.agents.permissions = AgentPermissions::FULL;
        panel.draft.model_alias = Some("qwen4-standard".into());
        let applied = panel.session.save(Some(panel.draft)).await.unwrap();
        let saved = store.load().unwrap().settings;
        assert_eq!(saved.agents.permissions, AgentPermissions::FULL);
        assert_eq!(
            SettingsSource.agent_permissions(&paths),
            Some(AgentPermissions::FULL)
        );
        // No managed model has a verified installation in this fixture.
        // The default must stay usable even when it could be saved live.
        if backend != Backend::External {
            assert!(
                applied
                    .message
                    .starts_with("Agent permissions applied. Other changes not applied: "),
                "{}",
                applied.message
            );
            assert!(applied.retry.unwrap() == draft(&saved));
            assert_ne!(saved.execution.managed_model(), Some("qwen4-standard"));
        } else {
            assert!(
                applied
                    .message
                    .starts_with("Agent permissions applied. Other changes pending: "),
                "{}",
                applied.message
            );
            assert!(applied.retry.is_none());
            assert_eq!(draft(&saved).model_alias.as_deref(), Some("qwen4-standard"));
            assert_eq!(saved.revision, 2, "the permissions, then the rest");
        }
    }
}

/// A daemon that records the settings it started from, as `quip daemon
/// run` and the service do. It runs turns only for an external model, so it
/// never starts a managed engine.
struct Daemon {
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<quip_runtime::Result<()>>,
}

#[derive(Clone, Copy)]
struct DaemonKind {
    /// Reads the prompt and skills at each turn, as current daemons do.
    live: bool,
    /// Started by the service, so settings changes go through it.
    service: bool,
}

impl Daemon {
    const FOREGROUND: DaemonKind = DaemonKind {
        live: true,
        service: false,
    };
    /// Only the tests of the platforms with a managed engine use it.
    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    const SERVICE: DaemonKind = DaemonKind {
        live: true,
        service: true,
    };
    /// A daemon from before the prompt and skills applied live.
    const OLDER: DaemonKind = DaemonKind {
        live: false,
        service: false,
    };

    async fn start(paths: &RuntimePaths, store: &SettingsStore, kind: DaemonKind) -> Self {
        let captured = store.load().unwrap();
        let execution = match &captured.settings.execution {
            ExecutionSettings::ExternalQwen(_) => captured
                .settings
                // The fake model never calls a tool that runs the helper.
                .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
                .unwrap(),
            _ => None,
        };
        let (ready, listening) = tokio::sync::oneshot::channel();
        let (stop, shutdown) = tokio::sync::oneshot::channel::<()>();
        let (recorder, state, startup) = (store.clone(), paths.state.clone(), captured.clone());
        let task = tokio::spawn(quip_runtime::serve_with_options(
            paths.clone(),
            ServeOptions {
                execution,
                service_id: kind.service.then(|| "io.quip.daemon.fixture".into()),
                settings: kind.live.then(|| {
                    quip_runtime::SettingsBaseline::new(
                        store.clone(),
                        Some(captured.clone()),
                        captured.settings.clone(),
                    )
                }),
                on_ready: Some(Box::new(move |identity| {
                    recorder
                        .record_applied(&state, Some(&startup), &startup.settings, identity, 1)
                        .map_err(|error| quip_runtime::RuntimeError::State(error.to_string()))?;
                    let _ = ready.send(());
                    Ok(())
                })),
                ..ServeOptions::default()
            },
            async move {
                let _ = shutdown.await;
            },
        ));
        tokio::time::timeout(Duration::from_secs(5), listening)
            .await
            .unwrap()
            .unwrap();
        Self { stop, task }
    }

    async fn stop(self) {
        self.stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

/// A daemon from before live settings reads the prompt only at startup, so
/// a prompt saved with permissions waits for a restart and the permissions
/// do not.
#[tokio::test]
async fn an_older_daemon_takes_the_permissions_now_and_the_prompt_at_a_restart() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = paths(root.path());
    let store = SettingsStore::open(&paths.config).unwrap();
    let mut initial = Settings::default();
    initial.agents.permissions = AgentPermissions::RESEARCH;
    store.initialize(initial).unwrap();
    let daemon = Daemon::start(&paths, &store, Daemon::OLDER).await;

    let mut panel = SettingsSource.open(&paths).unwrap();
    panel.draft.agents.permissions = AgentPermissions::FULL;
    panel.draft.system_prompt = "Bundled prompt edit.".into();
    let applied = panel.session.save(Some(panel.draft)).await.unwrap();
    assert_eq!(
        applied.message,
        "Agent permissions applied. Restart the foreground daemon to apply the other changes."
    );
    assert!(applied.retry.is_none());
    let saved = store.load().unwrap().settings;
    assert_eq!(saved.agents.permissions, AgentPermissions::FULL);
    assert_eq!(saved.system_prompt, "Bundled prompt edit.");
    assert_eq!(saved.revision, 2, "the permissions, then the prompt");
    daemon.stop().await;
}

/// The Default project trust row's saves reach a running daemon at its
/// next trust read, with no restart: a folder that no decision covers asks
/// about its MCP server under Ask, starts it without asking under Always
/// trust, and neither asks nor starts it under Never trust.
#[tokio::test]
async fn the_trust_fallback_row_applies_at_the_daemons_next_trust_read() {
    use quip_types::{
        BranchId, Command, CommandRequest, CommandResult, ProjectTrustView, SessionId,
        TrustPromptReason,
    };
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = paths(root.path());
    let store = SettingsStore::open(&paths.config).unwrap();
    store.initialize(Settings::default()).unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(project.join(".quip")).unwrap();
    std::fs::write(
        project.join(".quip/mcp.json"),
        r#"{"mcpServers":{"notes":{"command":"/bin/sh","args":["server.sh"]}}}"#,
    )
    .unwrap();
    std::fs::write(project.join("server.sh"), "exit 0\n").unwrap();
    let project = std::fs::canonicalize(project).unwrap();
    let daemon = Daemon::start(&paths, &store, Daemon::FOREGROUND).await;
    let mut client = Client::connect(&paths).await.unwrap();
    let created = ask(
        &mut client,
        ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: project.to_str().unwrap().into(),
            name: "trust fallback".into(),
            environment: None,
            tools: None,
        }))),
    )
    .await;
    let CommandResult::Session(session) = created.result else {
        panic!("expected a session");
    };
    let mut read = async || -> ProjectTrustView {
        let action = ClientAction::GetProjectTrust {
            session_id: session.id,
        };
        match bounded(client.request(action)).await.unwrap() {
            ServerResult::ProjectTrust(view) => *view,
            other => panic!("expected project trust, got {other:?}"),
        }
    };
    let view = read().await;
    assert_eq!(view.prompt, Some(TrustPromptReason::FirstSeen));
    assert!(!view.resources[0].admitted);

    let path = "default_project_trust";
    SettingsSource
        .replace_preference(&paths, path, Some("ask"), Some("always"))
        .await
        .unwrap();
    let view = read().await;
    assert_eq!(view.policy, quip_types::DefaultProjectTrust::Always);
    assert_eq!(view.prompt, None);
    assert!(view.effective_trusted && view.resources[0].admitted);

    SettingsSource
        .replace_preference(&paths, path, Some("always"), Some("never"))
        .await
        .unwrap();
    let view = read().await;
    assert_eq!(view.prompt, None);
    assert!(!view.effective_trusted && !view.resources[0].admitted);

    SettingsSource
        .replace_preference(&paths, path, Some("never"), Some("ask"))
        .await
        .unwrap();
    assert_eq!(read().await.prompt, Some(TrustPromptReason::FirstSeen));
    // Reading trust saves nothing.
    assert!(!paths.state.join("trust/projects.json").exists());
    drop(client);
    daemon.stop().await;
}

/// T29 end to end. While a running turn waits for the model, one save
/// changes the agent permissions (`immediate`), the prompt (`next_turn`)
/// and the model (`next_daemon_start`). The permissions and the prompt go
/// in the live write and the model alone in the rest. The turn's next
/// request offers the shell and keeps its prompt and model, and the daemon
/// names only the model as waiting for a restart.
#[tokio::test]
async fn a_save_writes_immediate_and_turn_leaves_first_and_restarts_only_for_the_model() {
    use quip_runtime::{ApplyClass, settings::apply::changes};
    fn classes(before: &Settings, after: &Settings) -> Vec<(String, ApplyClass)> {
        let mut found: Vec<_> = changes(before, after)
            .unwrap()
            .into_iter()
            .map(|change| (change.path, change.class))
            .collect();
        found.sort_unstable();
        found
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = model_fixture(&listener, NO_SHELL);
    let paths = paths(root.path());
    let store = SettingsStore::open(&paths.config).unwrap();
    let initial = store.load().unwrap();
    let daemon = Daemon::start(&paths, &store, Daemon::FOREGROUND).await;
    let mut client = Client::connect(&paths).await.unwrap();
    begin_turn(&mut client, &paths, root.path(), "List the project.").await;
    let (mut call, first) = model_request(&listener).await;
    assert!(offers(&first, "ls") && !offers(&first, "bash"));

    let (session, mut edited) = session(&paths);
    edited.agents.permissions = AgentPermissions::FULL;
    edited.system_prompt = "Bundled prompt edit.".into();
    edited.model_alias = Some("other-qwen".into());
    let candidate = session.candidate(&edited).unwrap();
    assert_eq!(
        classes(&initial.settings, &candidate),
        [
            ("agents.permissions.shell".to_owned(), ApplyClass::Immediate),
            ("execution.model".to_owned(), ApplyClass::DaemonStart),
            ("system_prompt".to_owned(), ApplyClass::NextTurn),
        ]
    );
    let seen = Seen::default();
    let recorder = Arc::clone(&seen);
    let control = SaveControl::new().0;
    let (applied, stamp) = session
        .save_candidate(
            Some(candidate),
            &control,
            move |session, settings, control| {
                recorder
                    .lock()
                    .unwrap()
                    .push((session.baseline(), settings.clone()));
                Box::pin(session.save_rest(settings, control))
            },
        )
        .await
        .unwrap();
    assert_eq!(
        applied.message,
        "Agent permissions and system prompt additions applied. Restart the foreground daemon to apply the other changes."
    );
    assert!(applied.retry.is_none());
    {
        let seen = seen.lock().unwrap();
        let [((Some(_), live), Some(rest))] = seen.as_slice() else {
            panic!("expected one call of the rest after a live write");
        };
        assert_eq!(
            classes(&initial.settings, live),
            [
                ("agents.permissions.shell".to_owned(), ApplyClass::Immediate),
                ("system_prompt".to_owned(), ApplyClass::NextTurn),
            ]
        );
        assert_eq!(
            classes(live, rest),
            [("execution.model".to_owned(), ApplyClass::DaemonStart)]
        );
    }
    let saved = store.load().unwrap();
    assert_eq!(stamp.as_ref(), Some(&saved.stamp));
    assert_eq!(saved.settings.revision, initial.settings.revision + 2);

    model_reply(
        &mut call,
        json!({"content":"I will list the directory.", "tool_calls":[{"index":0,"id":"listing","type":"function","function":{"name":"ls","arguments":"{\"path\":\".\"}"}}]}),
        "tool_calls",
    )
    .await;
    let (mut call, second) = model_request(&listener).await;
    assert!(offers(&second, "bash"), "immediate");
    // The permissions section goes with the restriction, and a running turn
    // keeps its prompt.
    assert!(system_prompt(&first).contains("Agent permissions now:"));
    assert!(!system_prompt(&second).contains("Agent permissions now:"));
    assert!(system_prompt(&first).starts_with(system_prompt(&second)));
    assert!(!system_prompt(&second).contains("Bundled prompt edit."));
    assert_eq!(second["model"], "fixture-qwen", "the model waits");
    model_reply(&mut call, json!({"content": "Done."}), "stop").await;

    // The daemon names only the model as waiting for a restart, and "Save
    // and apply" again with no edits still needs one.
    let (_client, status) = connect(&paths).await.unwrap();
    let live = status.settings.as_ref().unwrap();
    assert_eq!(live.hot, Some(saved.stamp.to_revision()));
    assert_eq!(live.restart_pending, ["execution.model"]);
    let record = store.load_applied(&paths.state).unwrap();
    assert_eq!(
        applied_state(Some(&saved.stamp), record.as_ref(), &status),
        quip_runtime::AppliedState::RestartRequired {
            paths: vec!["execution.model".into()]
        }
    );
    let apply = SettingsSource.open(&paths).unwrap();
    assert_eq!(
        apply.session.save(None).await.unwrap().message,
        "Settings saved. Restart the foreground daemon to apply them."
    );
    drop(client);
    daemon.stop().await;
}

/// T33. After a live save, "Save and apply" with no edits finds the daemon
/// current and restarts nothing. A setting read at startup still needs a
/// restart.
#[tokio::test]
async fn saving_with_no_edits_after_a_live_save_restarts_nothing() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let paths = paths(root.path());
    let store = SettingsStore::open(&paths.config).unwrap();
    store.initialize(Settings::default()).unwrap();
    let daemon = Daemon::start(&paths, &store, Daemon::FOREGROUND).await;

    let mut panel = SettingsSource.open(&paths).unwrap();
    panel.draft.agents.permissions = NO_SHELL;
    panel.session.save(Some(panel.draft)).await.unwrap();
    let apply = SettingsSource.open(&paths).unwrap();
    assert_eq!(
        apply.session.save(None).await.unwrap().message,
        "Shared settings applied."
    );

    // A hand edit of a setting the daemon reads at startup.
    let saved = store.load().unwrap();
    let mut edited = saved.settings.clone();
    edited.lightpanda_idle_timeout_seconds = 5;
    store.update(&saved.stamp, edited).unwrap();
    let apply = SettingsSource.open(&paths).unwrap();
    assert_eq!(
        apply.session.save(None).await.unwrap().message,
        "Settings saved. Restart the foreground daemon to apply them."
    );
    daemon.stop().await;
}

/// Reads one chat-completions request from the loopback model endpoint.
async fn model_request(listener: &TcpListener) -> (TcpStream, Value) {
    let (stream, _) = bounded(listener.accept()).await.unwrap();
    let mut stream = BufReader::new(stream);
    let mut length = None;
    loop {
        let mut line = String::new();
        assert!(bounded(stream.read_line(&mut line)).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.unwrap()];
    bounded(stream.read_exact(&mut body)).await.unwrap();
    (stream.into_inner(), serde_json::from_slice(&body).unwrap())
}

/// Answers a model request with one streamed delta.
async fn model_reply(stream: &mut TcpStream, delta: Value, finish: &str) {
    let body = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    bounded(stream.write_all(response.as_bytes()))
        .await
        .unwrap();
    bounded(stream.shutdown()).await.unwrap();
}

async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("bounded")
}

fn offers(request: &Value, name: &str) -> bool {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == name)
}

/// The system message a model request starts with.
fn system_prompt(request: &Value) -> &str {
    let message = &request["messages"][0];
    assert_eq!(message["role"], "system");
    message["content"].as_str().unwrap()
}

async fn ask(client: &mut Client, action: ClientAction) -> Box<quip_types::CommandOutcome> {
    match bounded(client.request(action)).await.unwrap() {
        ServerResult::Command(outcome) => outcome,
        _ => panic!("expected a command outcome"),
    }
}

/// A private state root for a daemon whose model is the loopback endpoint
/// `listener`, with `permissions` saved.
fn model_fixture(listener: &TcpListener, permissions: AgentPermissions) -> tempfile::TempDir {
    let root = tempfile::Builder::new()
        .prefix("quip-live-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = SettingsStore::open(&paths(root.path()).config).unwrap();
    let mut settings = external(
        "fixture-qwen",
        format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        ),
    );
    settings.agents.permissions = permissions;
    store.initialize(settings).unwrap();
    root
}

/// Creates a chat under `root` and starts a turn with `text`.
async fn begin_turn(client: &mut Client, paths: &RuntimePaths, root: &Path, text: &str) {
    use quip_types::{
        BranchId, Command, CommandRequest, CommandResult, Message, NodeId, Role, RunId, SessionId,
    };
    let cwd = root.join("project");
    std::fs::create_dir(&cwd).unwrap();
    let cwd = std::fs::canonicalize(cwd).unwrap();
    let environment = quip_runtime::EnvironmentStore::open(&paths.state)
        .unwrap()
        .save(vec![
            ("SHELL".into(), "/bin/sh".into()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ])
        .unwrap();
    let created = ask(
        client,
        ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: cwd.to_str().unwrap().into(),
            name: "live permissions".into(),
            environment: Some(environment),
            tools: None,
        }))),
    )
    .await;
    let CommandResult::Session(session) = created.result else {
        panic!("expected a session");
    };
    ask(
        client,
        ClientAction::StartTurn(Box::new(CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id: session.id,
            branch_id: session.active_branch,
            expected_revision: 0,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, text),
            from_queue: None,
            supersede: None,
        }))),
    )
    .await;
}

/// T18 end to end. While a foreground daemon waits for the model, a save of
/// full permissions with a model change applies the permissions to the
/// running turn's next request; the model waits for a restart.
#[tokio::test]
async fn a_permission_saved_with_a_model_reaches_the_next_request_of_a_running_turn() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = model_fixture(&listener, AgentPermissions::RESEARCH);
    let paths = paths(root.path());
    let store = SettingsStore::open(&paths.config).unwrap();
    let daemon = Daemon::start(&paths, &store, Daemon::FOREGROUND).await;
    let mut client = Client::connect(&paths).await.unwrap();
    begin_turn(
        &mut client,
        &paths,
        root.path(),
        "List the project, then change it.",
    )
    .await;

    let (mut call, first) = model_request(&listener).await;
    assert!(offers(&first, "ls") && !offers(&first, "bash") && !offers(&first, "write"));
    assert_eq!(first["model"], "fixture-qwen");
    let mut panel = SettingsSource.open(&paths).unwrap();
    panel.draft.agents.permissions = AgentPermissions::FULL;
    panel.draft.model_alias = Some("other-qwen".into());
    let applied = panel.session.save(Some(panel.draft)).await.unwrap();
    assert_eq!(
        applied.message,
        "Agent permissions applied. Restart the foreground daemon to apply the other changes."
    );
    assert!(applied.retry.is_none());

    model_reply(
        &mut call,
        json!({"content":"I will list the directory.", "tool_calls":[{"index":0,"id":"listing","type":"function","function":{"name":"ls","arguments":"{\"path\":\".\"}"}}]}),
        "tool_calls",
    )
    .await;
    let (mut call, second) = model_request(&listener).await;
    assert!(offers(&second, "bash") && offers(&second, "write"));
    assert_eq!(second["model"], "fixture-qwen", "the model waits");
    model_reply(&mut call, json!({"content": "Done."}), "stop").await;
    drop(client);
    daemon.stop().await;
}
