//! Make a verified companion available to this chat. Setup normally makes
//! its selected model the default. Here only the engine can change.

use super::{Machine, connect, local_managed_model, machine::System};
use quip_models::{
    catalog::{CatalogEntry, catalog_entry},
    download::DownloadCancellation,
};
use quip_runtime::{
    CredentialMode, ExecutionSettings, RuntimePaths, Settings, SettingsSnapshot, SettingsStamp,
    SettingsStore, applied_state,
    engine::{
        linux_provision::{Build, ENVIRONMENTS, StagedUpgrade},
        omlx::provision,
    },
    service::{ManagerState, ServiceError, ServiceStatus},
};
use quip_types::{DaemonIdentity, EngineBackend, LifecycleStatus};
use std::path::Path;

const PLATFORM: &str = "This host needs a supported managed engine. Check Quip setup on the host.";
const PROFILE: &str =
    "Could not verify the managed engine installation. Run quip doctor on the host.";
const WEIGHTS: &str = "Model files need verification. Check the installation in /model.";
const STALE: &str = "Host settings changed. Reopen /model and try again.";
const SERVICE: &str = "Could not verify the running Quip service. Check quip status on the host.";
const BUSY: &str = "Quip is busy. Wait for active work to finish, then choose the model again.";
const STAGING: &str =
    "Wait for setup or the model download to finish, then choose the model again.";
const INSTALL: &str =
    "Could not prepare the pinned engine. Check disk space and connectivity on the host.";

type Result<T> = std::result::Result<T, &'static str>;

fn snapshot(store: &SettingsStore, expected: Option<&SettingsStamp>) -> Result<SettingsSnapshot> {
    let current = store.load().map_err(|_| PLATFORM)?;
    if expected.is_some_and(|stamp| stamp != &current.stamp) {
        return Err(STALE);
    }
    Ok(current)
}

/// Only an installation with a matching receipt may opt into an upgrade.
/// Setup and the daemon discover Linux generations by their ready receipts.
fn upgrade(
    state: &Path,
    execution: &ExecutionSettings,
    entry: &CatalogEntry,
) -> Result<Option<EngineBackend>> {
    match execution {
        ExecutionSettings::ManagedOmlx(mac) => {
            let root = state.join("omlx-environments");
            let supported =
                provision::supports_model(&root, &mac.python, entry).map_err(|_| PROFILE)?;
            Ok((!supported).then_some(EngineBackend::Omlx))
        }
        ExecutionSettings::ManagedLlamaCpp(linux) => {
            let root = state.join(ENVIRONMENTS);
            let default = catalog_entry(&linux.model).ok_or(PROFILE)?;
            if Build::B13805
                .installed(&root)
                .map_err(|_| PROFILE)?
                .is_some()
            {
                return Ok(None);
            }
            if Build::for_model(default) != Build::B13085
                || Build::B13085
                    .installed(&root)
                    .map_err(|_| PROFILE)?
                    .is_none()
            {
                return Err(PROFILE);
            }
            Ok((Build::for_model(entry) == Build::B13805).then_some(EngineBackend::LlamaCpp))
        }
        _ => Err(PLATFORM),
    }
}

fn owned(status: &LifecycleStatus, registration: &ServiceStatus) -> Result<()> {
    let daemon = &status.identity;
    if daemon.service_id.is_none() {
        return Err(
            "A foreground daemon cannot upgrade its engine. Start the Quip service on the host.",
        );
    }
    if status.update_busy || !status.admission_open || status.operation.is_some() {
        return Err(BUSY);
    }
    if !registration.installed
        || !registration.enabled
        || registration.inhibited
        || registration.manager_state != ManagerState::Running
        || registration.pending.is_some()
        || registration.daemon.as_ref() != Some(daemon)
        || registration.executable.as_ref() != Some(&daemon.executable)
        || daemon.service_id.as_ref() != Some(&registration.service_id)
    {
        return Err(SERVICE);
    }
    Ok(())
}

/// Check ownership and idleness on both sides of the potentially long
/// download. Activation checks the daemon identity again under its lock
/// and uses a non-forced shutdown to catch work admitted in the meantime.
async fn inspect(
    paths: &RuntimePaths,
    store: &SettingsStore,
    stamp: &SettingsStamp,
    backend: EngineBackend,
) -> Result<(quip_runtime::service::ServiceManager, DaemonIdentity)> {
    let (mut client, status) = connect(paths).await.map_err(|_| SERVICE)?;
    let applied = store.load_applied(&paths.state).map_err(|_| SERVICE)?;
    if !applied_state(Some(stamp), applied.as_ref(), &status).is_applied() {
        return Err(STALE);
    }
    let service = crate::setup_cli::user_service(paths.clone(), status.identity.executable.clone())
        .map_err(|_| SERVICE)?;
    owned(&status, &service.status().await.map_err(|_| SERVICE)?)?;
    let engine = crate::engine_status(&mut client).await.ok_or(SERVICE)?;
    if engine.backend != backend {
        return Err(PROFILE);
    }
    if engine.probe.is_some()
        || engine.gpu_wait.is_some()
        || !engine.assignments.is_empty()
        || !engine.affected_runs.is_empty()
        || engine.activity.is_some_and(|activity| {
            activity.active_requests > 0
                || activity.queued_requests > 0
                || activity.loading_models > 0
        })
    {
        return Err(BUSY);
    }
    Ok((service, status.identity))
}

fn new_python(current: &Settings, python: &Path) -> Result<Settings> {
    let mut desired = current.clone();
    let ExecutionSettings::ManagedOmlx(mac) = &mut desired.execution else {
        return Err(PLATFORM);
    };
    mac.python = python.to_owned();
    Ok(desired)
}

fn activation_error(error: ServiceError) -> &'static str {
    match error {
        ServiceError::Busy(_) => BUSY,
        ServiceError::SettingsRestored(_) => {
            "The new engine failed to start. Quip restored the previous service and settings."
        }
        ServiceError::Degraded(_) => "Service recovery is required. Check quip doctor on the host.",
        _ => SERVICE,
    }
}

pub(crate) async fn model(
    paths: &RuntimePaths,
    model: &str,
    expected: Option<&SettingsStamp>,
    check: impl Fn() -> Result<()> + Send + Sync,
) -> Result<()> {
    if paths.is_remote() {
        return Err(PLATFORM);
    }
    check()?;
    let entry = catalog_entry(model).ok_or("This model is unavailable in the host's catalog.")?;
    let store = SettingsStore::open(&paths.config).map_err(|_| PLATFORM)?;
    let _setup = store.lock_setup().map_err(|_| STAGING)?;
    let current = snapshot(&store, expected)?;
    let settings = &current.settings;
    let default = local_managed_model(&settings.execution).map_err(|_| PLATFORM)?;
    let _model = store.lock_model_download(entry.id).map_err(|_| STAGING)?;
    let verify = || {
        System
            .check_model(&paths.config, settings, entry.id)
            .map_err(|_| WEIGHTS)
    };
    verify()?;
    let Some(backend) = upgrade(&paths.state, &settings.execution, entry)? else {
        return check();
    };
    if entry.id == default {
        return Err(PROFILE);
    }
    let _default = store.lock_model_download(default).map_err(|_| STAGING)?;
    let (_, daemon) = inspect(paths, &store, &current.stamp, backend).await?;
    let preflight = |candidate: &Settings| {
        crate::daemon_cli::prepare_execution(
            paths,
            candidate,
            daemon.executable.clone(),
            CredentialMode::Service,
        )
        .map(|_| ())
        .map_err(|_| PROFILE)
    };
    preflight(settings)?;
    check()?;
    let token = DownloadCancellation::new();
    let (desired, staged) = match backend {
        EngineBackend::Omlx => {
            let root = paths.state.join("omlx-environments");
            let env = provision::provision(&root, &token, |_| {})
                .await
                .map_err(|_| INSTALL)?;
            let desired = new_python(settings, env.python())?;
            if upgrade(&paths.state, &desired.execution, entry)?.is_some() {
                return Err(PROFILE);
            }
            (desired, None)
        }
        EngineBackend::LlamaCpp => {
            let staged = StagedUpgrade::prepare(&paths.state, &token)
                .await
                .map_err(|_| INSTALL)?;
            (settings.clone(), Some(staged))
        }
        _ => return Err(PLATFORM),
    };
    check()?;
    snapshot(&store, Some(&current.stamp))?;
    verify()?;
    preflight(&desired)?;
    let (service, live) = inspect(paths, &store, &current.stamp, backend).await?;
    if daemon != live {
        return Err(SERVICE);
    }
    // The status round trip can outlive either installation. Check the
    // rollback generation and the selected Mac interpreter again before
    // stopping the daemon. Linux checks its staged receipt on publication.
    if upgrade(&paths.state, &settings.execution, entry)? != Some(backend) {
        return Err(PROFILE);
    }
    if backend == EngineBackend::Omlx && upgrade(&paths.state, &desired.execution, entry)?.is_some()
    {
        return Err(PROFILE);
    }
    check()?;
    let started = match staged {
        Some(upgrade) => {
            service
                .activate_linux_upgrade(&current, &daemon, upgrade)
                .await
        }
        None => {
            service
                .activate_settings(&current.stamp, desired, &daemon)
                .await
        }
    }
    .map_err(activation_error)?;
    if started
        .daemon
        .is_none_or(|new| new.instance_id == daemon.instance_id)
    {
        return Err(SERVICE);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_runtime::{ManagedOmlxSettings, service::ServicePlatform};
    use quip_types::CommandId;

    const MUSE: &str = "muse-glimmer-1-5-standard";

    #[test]
    fn preparing_a_companion_preserves_the_saved_default_and_preferences() {
        let mut mac = ManagedOmlxSettings::new("/fixture/previous".into());
        mac.model = "qwen4-standard".into();
        mac.instances = std::num::NonZeroU32::new(2);
        mac.os_reserve_percent = 30;
        let before = Settings {
            execution: ExecutionSettings::ManagedOmlx(mac.clone()),
            auto_update: false,
            ..Settings::default()
        };
        let python = Path::new("/fixture/current");
        let after = new_python(&before, python).unwrap();
        mac.python = python.to_owned();
        assert!(
            after
                == Settings {
                    execution: ExecutionSettings::ManagedOmlx(mac),
                    ..before.clone()
                }
        );
        assert_eq!(after.execution.managed_model(), Some("qwen4-standard"));
        let root = tempfile::tempdir().unwrap();
        let muse = catalog_entry(MUSE).unwrap();
        assert_eq!(upgrade(root.path(), &before.execution, muse), Err(PROFILE));
        let linux = ExecutionSettings::ManagedLlamaCpp(Default::default());
        assert_eq!(upgrade(root.path(), &linux, muse), Err(PROFILE));
        assert_eq!(
            upgrade(root.path(), &ExecutionSettings::JournalOnly, muse),
            Err(PLATFORM)
        );
    }

    #[test]
    fn activation_requires_the_idle_owned_daemon() {
        let mut status = LifecycleStatus {
            identity: DaemonIdentity {
                instance_id: CommandId::new(),
                pid: 1,
                state_dir: "/fixture/state".into(),
                config_dir: "/fixture/config".into(),
                executable: "/fixture/quip".into(),
                service_id: Some("fixture".into()),
            },
            generation: 1,
            admission_open: true,
            operation: None,
            settings: None,
            goals_paused_at_startup: 0,
            update_busy: false,
        };
        let mut registration = ServiceStatus {
            service_id: "fixture".into(),
            platform: ServicePlatform::Launchd,
            registration: "/fixture/service".into(),
            installed: true,
            executable: Some(status.identity.executable.clone()),
            previous_executable: None,
            enabled: true,
            inhibited: false,
            manager_state: ManagerState::Running,
            generation: 1,
            pending: None,
            daemon: Some(status.identity.clone()),
        };
        owned(&status, &registration).unwrap();
        status.update_busy = true;
        assert_eq!(owned(&status, &registration), Err(BUSY));
        status.update_busy = false;
        registration.pending = Some("updating".into());
        assert_eq!(owned(&status, &registration), Err(SERVICE));
        registration.pending = None;
        status.identity.instance_id = CommandId::new();
        assert_eq!(owned(&status, &registration), Err(SERVICE));
        status.identity.service_id = None;
        assert!(
            owned(&status, &registration)
                .unwrap_err()
                .contains("foreground")
        );
    }

    #[tokio::test]
    async fn rejects_a_forwarded_socket_stale_profile_or_unverified_model_before_provisioning() {
        let root = tempfile::tempdir().unwrap();
        let mut paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let current = store
            .initialize(Settings {
                execution: if cfg!(target_os = "macos") {
                    ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new(
                        "/fixture/python".into(),
                    ))
                } else {
                    ExecutionSettings::ManagedLlamaCpp(Default::default())
                },
                ..Settings::default()
            })
            .unwrap();
        let mut stale = current.stamp.clone();
        stale.revision += 1;
        assert_eq!(
            model(&paths, MUSE, Some(&stale), || Ok(())).await,
            Err(STALE)
        );
        assert_eq!(
            model(&paths, MUSE, None, || Err("changed")).await,
            Err("changed")
        );
        if local_managed_model(&current.settings.execution).is_ok() {
            assert_eq!(
                model(&paths, MUSE, Some(&current.stamp), || Ok(())).await,
                Err(WEIGHTS)
            );
        }
        paths.remote = true;
        assert_eq!(model(&paths, MUSE, None, || Ok(())).await, Err(PLATFORM));
        assert_eq!(store.load().unwrap().toml, current.toml);
        assert!(!paths.state.exists());
    }
}
