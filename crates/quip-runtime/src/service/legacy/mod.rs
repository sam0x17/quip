//! Verify and park the two launch agents the earlier install shipped, without
//! editing their files.

mod registration;

use super::{
    Layout, ManagerState, ServiceError, ServiceManager, ServicePlatform, ServiceResult,
    manager::{parse_launchd_view, utf8},
    ownership::OperationLock,
};
use crate::engine::omlx::{LocalOmlxControl, OmlxError, OmlxStatus};
use registration::{Registration, inspect, owned_directory, read_owned_file};
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, Metadata},
    io,
    net::{Ipv4Addr, SocketAddrV4, TcpListener},
    num::NonZeroU16,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::{Instant, sleep};

pub(super) const PORT: NonZeroU16 = NonZeroU16::new(8000).unwrap();
/// The launch agent labels the earlier install shipped, the later one first.
/// launchd knows its jobs by these names.
const LABELS: [&str; 2] = ["dev.qwen-pi.omlx", "com.sam.qwen4-abliterated-harness"];
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const STOP_TIMEOUT: Duration = Duration::from_secs(60);
const START_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_SETTINGS_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LegacySnapshot {
    runtime: PathBuf,
    lease: LeaseIdentity,
    jobs: Vec<LegacyJob>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyJob {
    registration: Registration,
    enabled: bool,
    pid: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LeaseIdentity {
    device: u64,
    inode: u64,
}

struct ObservedJob {
    registration: Registration,
    enabled: bool,
    state: ManagerState,
    pid: Option<u32>,
}

impl LegacySnapshot {
    pub(super) fn lock(&self, layout: &Layout) -> ServiceResult<OperationLock> {
        self.verify_source(layout)?;
        let (lock, identity) = lock_existing(&self.runtime, layout.identity.uid)?;
        if identity != self.lease {
            return Err(ownership("operation lock identity changed"));
        }
        legacy_api_key(&self.runtime, layout.identity.uid)?;
        Ok(lock)
    }

    pub(super) fn is_same_source(&self, source_runtime: &Path) -> ServiceResult<bool> {
        Ok(fs::canonicalize(source_runtime)? == self.runtime)
    }

    fn verify_source(&self, layout: &Layout) -> ServiceResult<()> {
        if layout.identity.platform != ServicePlatform::Launchd {
            return Err(ServiceError::Invalid(
                "taking over your previous setup's service requires launchd".into(),
            ));
        }
        if owned_directory(&self.runtime, layout.identity.uid)? != self.runtime {
            return Err(ownership("source runtime identity changed"));
        }
        check_separate_runtime(&self.runtime, layout)?;
        Ok(())
    }

    fn verify_lease_name(&self, layout: &Layout) -> ServiceResult<()> {
        if lease_at(&self.runtime.join(".setup.lock"), layout.identity.uid)? != self.lease {
            return Err(ownership("operation lock identity changed"));
        }
        Ok(())
    }

    fn compare(&self, observed: &[ObservedJob]) -> ServiceResult<()> {
        if self.jobs.is_empty()
            || observed.len() != self.jobs.len()
            || observed
                .iter()
                .zip(&self.jobs)
                .any(|(observed, saved)| observed.registration != saved.registration)
        {
            return Err(ownership("registered launch agents changed after review"));
        }
        Ok(())
    }
}

impl ServiceManager {
    pub(super) async fn snapshot_legacy(
        &self,
        layout: &Layout,
        source_runtime: &Path,
    ) -> ServiceResult<(LegacySnapshot, OperationLock)> {
        if layout.identity.platform != ServicePlatform::Launchd {
            return Err(ServiceError::Invalid(
                "taking over your previous setup's service requires launchd".into(),
            ));
        }
        let runtime = owned_directory(source_runtime, layout.identity.uid)?;
        check_separate_runtime(&runtime, layout)?;
        let (lock, lease) = lock_existing(&runtime, layout.identity.uid)?;
        legacy_api_key(&runtime, layout.identity.uid)?;
        let observed = self.observe_legacy(layout, &runtime).await?;
        if observed.is_empty() {
            return Err(ownership(
                "no owned launch agent exists for the selected source",
            ));
        }
        let jobs = observed
            .into_iter()
            .map(|job| {
                // RunAtLoad cannot reproduce an enabled, loaded but stopped job
                // on rollback. The earlier install's stop unloads its registration.
                if job.state == ManagerState::Stopped || job.pid.is_some() && !job.enabled {
                    return Err(ServiceError::Busy(
                        "the launch state of your previous setup cannot be restored. Start it normally or stop it before retrying".into(),
                    ));
                }
                Ok(LegacyJob {
                    registration: job.registration,
                    enabled: job.enabled,
                    pid: job.pid,
                })
            })
            .collect::<ServiceResult<Vec<_>>>()?;
        let snapshot = LegacySnapshot {
            runtime,
            lease,
            jobs,
        };
        let running = snapshot
            .jobs
            .iter()
            .filter_map(|job| job.pid)
            .collect::<Vec<_>>();
        match running.as_slice() {
            [] => require_port_free()?,
            &[pid] => self.require_legacy_idle(layout, &snapshot, pid).await?,
            _ => return Err(ownership("multiple legacy jobs claim the inference port")),
        }
        self.check_initial_jobs(layout, &snapshot).await?;
        Ok((snapshot, lock))
    }

    pub(super) async fn park_legacy(
        &self,
        layout: &Layout,
        snapshot: &LegacySnapshot,
    ) -> ServiceResult<()> {
        legacy_api_key(&snapshot.runtime, layout.identity.uid)?;
        let observed = self.check_initial_jobs(layout, snapshot).await?;
        for job in &observed {
            if let Some(pid) = job.pid {
                self.require_legacy_idle(layout, snapshot, pid).await?;
            }
        }
        if observed.iter().all(|job| job.pid.is_none()) {
            require_port_free()?;
        }
        for job in &snapshot.jobs {
            let current = self.observe_expected(layout, snapshot, job).await?;
            if current.enabled {
                self.checked(
                    layout,
                    "disable your previous setup",
                    vec![
                        "disable".into(),
                        target(layout, &job.registration.label).into(),
                    ],
                )
                .await?;
            }
            let current = self.observe_expected(layout, snapshot, job).await?;
            if current.enabled {
                return Err(ownership("launchd did not disable the original job"));
            }
            if let Some(pid) = current.pid {
                self.require_legacy_idle(layout, snapshot, pid).await?;
                let rechecked = self.observe_expected(layout, snapshot, job).await?;
                if rechecked.pid != Some(pid) || rechecked.enabled {
                    return Err(ownership("job changed during its final idle check"));
                }
            }
            if current.state != ManagerState::Unloaded {
                self.checked(
                    layout,
                    "unload your previous setup",
                    vec![
                        "bootout".into(),
                        target(layout, &job.registration.label).into(),
                    ],
                )
                .await?;
            }
        }
        let deadline = Instant::now() + STOP_TIMEOUT;
        loop {
            match self.verify_legacy_parked(layout, snapshot).await {
                Ok(()) if port_is_free()? => return Ok(()),
                Ok(()) | Err(ServiceError::ManagerTransition(_)) if Instant::now() < deadline => {
                    sleep(POLL_INTERVAL).await;
                }
                Ok(()) => return require_port_free(),
                Err(error) => return Err(error),
            }
        }
    }

    pub(super) async fn verify_legacy_parked(
        &self,
        layout: &Layout,
        snapshot: &LegacySnapshot,
    ) -> ServiceResult<()> {
        snapshot.verify_source(layout)?;
        let observed = self.observe_legacy(layout, &snapshot.runtime).await?;
        snapshot.compare(&observed)?;
        if observed.iter().any(|job| job.enabled) {
            return Err(ownership("the original launch agent is enabled"));
        }
        if observed
            .iter()
            .any(|job| job.state != ManagerState::Unloaded)
        {
            return Err(ServiceError::ManagerTransition(
                "the original launch agent has not unloaded".into(),
            ));
        }
        Ok(())
    }

    pub(super) async fn restore_legacy(
        &self,
        layout: &Layout,
        snapshot: &LegacySnapshot,
    ) -> ServiceResult<()> {
        snapshot.verify_source(layout)?;
        snapshot.verify_lease_name(layout)?;
        legacy_api_key(&snapshot.runtime, layout.identity.uid)?;
        let observed = self.observe_legacy(layout, &snapshot.runtime).await?;
        snapshot.compare(&observed)?;
        if observed
            .iter()
            .zip(&snapshot.jobs)
            .any(|(current, original)| {
                original.pid.is_none() && current.state != ManagerState::Unloaded
            })
        {
            return Err(ownership("a previously unloaded launch agent was started"));
        }
        for original in &snapshot.jobs {
            let current = self
                .observe_job(layout, &snapshot.runtime, &original.registration.label)
                .await?
                .filter(|job| job.registration == original.registration)
                .ok_or_else(|| ownership("original job changed before restoration"))?;
            if original.pid.is_none() && current.state != ManagerState::Unloaded {
                return Err(ownership("a previously unloaded launch agent was started"));
            }
            if original.pid.is_some() && current.state == ManagerState::Unloaded {
                require_port_free()?;
            }
            if current.enabled != original.enabled {
                let operation = if original.enabled {
                    "enable"
                } else {
                    "disable"
                };
                self.checked(
                    layout,
                    "restore your previous setup's enablement",
                    vec![
                        operation.into(),
                        target(layout, &original.registration.label).into(),
                    ],
                )
                .await?;
            }
            match (original.pid, current.state) {
                (Some(_), ManagerState::Unloaded) => {
                    self.checked(
                        layout,
                        "bootstrap your previous setup",
                        vec![
                            "bootstrap".into(),
                            domain(layout).into(),
                            original.registration.path.clone().into_os_string(),
                        ],
                    )
                    .await?;
                }
                (Some(_), ManagerState::Stopped) => {
                    require_port_free()?;
                    self.checked(
                        layout,
                        "start your previous setup",
                        vec![
                            "kickstart".into(),
                            target(layout, &original.registration.label).into(),
                        ],
                    )
                    .await?;
                }
                _ => {}
            }
        }
        self.wait_for_legacy_restore(layout, snapshot).await
    }

    async fn wait_for_legacy_restore(
        &self,
        layout: &Layout,
        snapshot: &LegacySnapshot,
    ) -> ServiceResult<()> {
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            match self.verify_legacy_restore(layout, snapshot).await {
                Ok(()) => return Ok(()),
                Err(ServiceError::ManagerTransition(_)) if Instant::now() < deadline => {
                    sleep(POLL_INTERVAL).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub(super) async fn verify_legacy_restore(
        &self,
        layout: &Layout,
        snapshot: &LegacySnapshot,
    ) -> ServiceResult<()> {
        let observed = self.observe_legacy(layout, &snapshot.runtime).await?;
        snapshot.compare(&observed)?;
        for (current, original) in observed.iter().zip(&snapshot.jobs) {
            if current.enabled != original.enabled
                || original.pid.is_none() && current.state != ManagerState::Unloaded
            {
                return Err(ownership("restored launch state differs from the original"));
            }
            if original.pid.is_some() {
                let pid = current.pid.ok_or_else(|| {
                    ServiceError::ManagerTransition(
                        "waiting for the original job of your previous setup".into(),
                    )
                })?;
                self.legacy_status(layout, snapshot, pid).await?;
            }
        }
        Ok(())
    }

    async fn check_initial_jobs(
        &self,
        layout: &Layout,
        snapshot: &LegacySnapshot,
    ) -> ServiceResult<Vec<ObservedJob>> {
        snapshot.verify_source(layout)?;
        snapshot.verify_lease_name(layout)?;
        let observed = self.observe_legacy(layout, &snapshot.runtime).await?;
        snapshot.compare(&observed)?;
        for (current, original) in observed.iter().zip(&snapshot.jobs) {
            check_initial_job(current, original)?;
        }
        Ok(observed)
    }

    async fn observe_expected(
        &self,
        layout: &Layout,
        snapshot: &LegacySnapshot,
        original: &LegacyJob,
    ) -> ServiceResult<ObservedJob> {
        snapshot.verify_lease_name(layout)?;
        let observed = self
            .observe_job(layout, &snapshot.runtime, &original.registration.label)
            .await?
            .filter(|job| job.registration == original.registration)
            .ok_or_else(|| ownership("original job changed before it was parked"))?;
        check_initial_job(&observed, original)?;
        Ok(observed)
    }

    async fn observe_legacy(
        &self,
        layout: &Layout,
        runtime: &Path,
    ) -> ServiceResult<Vec<ObservedJob>> {
        let mut jobs = Vec::with_capacity(LABELS.len());
        for label in LABELS {
            if let Some(job) = self.observe_job(layout, runtime, label).await? {
                jobs.push(job);
            }
        }
        Ok(jobs)
    }

    async fn observe_job(
        &self,
        layout: &Layout,
        runtime: &Path,
        label: &str,
    ) -> ServiceResult<Option<ObservedJob>> {
        if !LABELS.contains(&label) {
            return Err(ownership("has an unrecognized service label"));
        }
        let path = layout
            .identity
            .home
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"));
        let registration = inspect(&path, label, runtime, layout.identity.uid)?;
        let (enabled, output) = self.launchd_service(layout, label).await?;
        let Some(registration) = registration else {
            return if output.is_none() {
                Ok(None)
            } else {
                Err(ownership(
                    "launchd has a legacy label without its owned property list",
                ))
            };
        };
        let (state, pid) = match output {
            None => (ManagerState::Unloaded, None),
            Some(output) => {
                let output = utf8(&output.stdout)?;
                let view = parse_launchd_view(output, &path, enabled)?;
                if view.program.as_ref() != Some(&registration.program) {
                    return Err(ownership(
                        "launchd loaded a different program for the legacy label",
                    ));
                }
                registration.verify_loaded(output)?;
                (view.state, view.pid)
            }
        };
        Ok(Some(ObservedJob {
            registration,
            enabled,
            state,
            pid,
        }))
    }

    async fn require_legacy_idle(
        &self,
        layout: &Layout,
        snapshot: &LegacySnapshot,
        pid: u32,
    ) -> ServiceResult<()> {
        if !self.legacy_status(layout, snapshot, pid).await?.is_idle() {
            return Err(ServiceError::Busy(
                "your previous setup is handling or queuing a request or loading a model".into(),
            ));
        }
        Ok(())
    }

    async fn legacy_status(
        &self,
        layout: &Layout,
        snapshot: &LegacySnapshot,
        pid: u32,
    ) -> ServiceResult<OmlxStatus> {
        let auth = legacy_api_key(&snapshot.runtime, layout.identity.uid)?;
        let control = LocalOmlxControl::with_optional_auth(address(), auth.as_deref())
            .map_err(|_| ownership("has an invalid oMLX control credential"))?;
        match control.inspect_using(pid, self.runner.as_ref()).await {
            Ok(status) => Ok(status),
            Err(OmlxError::Starting | OmlxError::Unreachable) => {
                Err(ServiceError::ManagerTransition(
                    "the original listener of your previous setup is unavailable".into(),
                ))
            }
            Err(_) => Err(ownership(
                "could not verify the original oMLX listener and status",
            )),
        }
    }
}

fn check_initial_job(current: &ObservedJob, original: &LegacyJob) -> ServiceResult<()> {
    if current.pid.is_some() && current.pid != original.pid
        || original.pid.is_none() && current.state != ManagerState::Unloaded
        || !original.enabled && current.enabled
        || original.pid.is_some() && current.pid.is_none() && current.enabled
    {
        return Err(ServiceError::Busy(
            "the launch state of your previous setup changed after review".into(),
        ));
    }
    Ok(())
}

fn domain(layout: &Layout) -> String {
    format!("gui/{}", layout.identity.uid)
}

fn target(layout: &Layout, label: &str) -> String {
    format!("{}/{label}", domain(layout))
}

fn address() -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, PORT.get())
}

#[cfg(test)]
pub(super) use registration::tests::setup_fixture;

// Let an isolated cutover fixture check an ephemeral port without competing
// with another test (or an actual instance) for the legacy listener.
#[cfg(test)]
tokio::task_local! {
    pub(super) static TEST_PORT: u16;
}

fn port_is_free() -> ServiceResult<bool> {
    let endpoint = address();
    #[cfg(test)]
    let endpoint = TEST_PORT
        .try_with(|port| SocketAddrV4::new(*endpoint.ip(), *port))
        .unwrap_or(endpoint);
    match TcpListener::bind(endpoint) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn require_port_free() -> ServiceResult<()> {
    if !port_is_free()? {
        return Err(ServiceError::Busy(format!(
            "legacy inference port {PORT} is occupied"
        )));
    }
    Ok(())
}

fn legacy_api_key(runtime: &Path, uid: u32) -> ServiceResult<Option<String>> {
    #[derive(Deserialize)]
    struct Settings {
        server: Server,
        auth: Option<Auth>,
    }

    #[derive(Deserialize)]
    struct Server {
        host: Ipv4Addr,
        port: NonZeroU16,
    }

    #[derive(Deserialize)]
    struct Auth {
        api_key: Option<String>,
    }

    let base = owned_directory(&runtime.join("omlx"), uid)?;
    let bytes = read_owned_file(&base.join("settings.json"), uid, MAX_SETTINGS_BYTES)?
        .ok_or_else(|| ownership("oMLX settings are missing"))?;
    let settings: Settings =
        serde_json::from_slice(&bytes).map_err(|_| ownership("oMLX settings are invalid"))?;
    if settings.server.host != Ipv4Addr::LOCALHOST || settings.server.port != PORT {
        return Err(ownership(
            "oMLX settings do not use the legacy loopback address",
        ));
    }
    Ok(settings
        .auth
        .and_then(|auth| auth.api_key)
        .filter(|key| !key.is_empty()))
}

fn check_separate_runtime(runtime: &Path, layout: &Layout) -> ServiceResult<()> {
    for destination in [&layout.identity.state, &layout.identity.config] {
        if runtime.starts_with(destination) || destination.starts_with(runtime) {
            return Err(ownership(
                "the source runtime overlaps the Quip installation",
            ));
        }
    }
    Ok(())
}

fn lock_existing(runtime: &Path, uid: u32) -> ServiceResult<(OperationLock, LeaseIdentity)> {
    let path = runtime.join(".setup.lock");
    let expected = lease_at(&path, uid)?;
    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = File::from(rustix::fs::open(&path, flags, Mode::empty()).map_err(io::Error::from)?);
    if lease_metadata(&file.metadata()?, uid)? != expected {
        return Err(ownership("operation lock changed while opening it"));
    }
    fs2::FileExt::try_lock_exclusive(&file).map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            ServiceError::Busy("your previous setup is applying its setup or settings".into())
        } else {
            error.into()
        }
    })?;
    let lock = OperationLock::held(file);
    if lease_at(&path, uid)? != expected {
        return Err(ownership("operation lock was replaced"));
    }
    Ok((lock, expected))
}

fn lease_at(path: &Path, uid: u32) -> ServiceResult<LeaseIdentity> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            ownership("the setup lock of your previous setup is missing")
        } else {
            error.into()
        }
    })?;
    lease_metadata(&metadata, uid)
}

fn lease_metadata(metadata: &Metadata, uid: u32) -> ServiceResult<LeaseIdentity> {
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != uid
        || metadata.mode() & 0o022 != 0
    {
        return Err(ownership("operation lock is not an owned regular file"));
    }
    Ok(LeaseIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

fn ownership(problem: &str) -> ServiceError {
    ServiceError::Ownership(format!("service of your previous setup: {problem}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn legacy_lease_is_exclusive_and_never_created_or_rewritten() {
        let source = tempfile::tempdir().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let path = source.path().join(".setup.lock");
        assert!(lock_existing(source.path(), uid).is_err());
        assert!(!path.exists());
        let sentinel = b"legacy lock contents";
        fs::write(&path, sentinel).unwrap();
        let (lock, identity) = lock_existing(source.path(), uid).unwrap();
        assert!(matches!(
            lock_existing(source.path(), uid),
            Err(ServiceError::Busy(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), sentinel);
        let moved = source.path().join("previous-lock");
        fs::rename(&path, &moved).unwrap();
        symlink(&moved, &path).unwrap();
        assert!(lock_existing(source.path(), uid).is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"replacement").unwrap();
        let (_, replacement) = lock_existing(source.path(), uid).unwrap();
        assert_ne!(identity, replacement);
        drop(lock);
        assert_eq!(fs::read(&moved).unwrap(), sentinel);
    }

    /// A process that another thread starts while the lease is held shares
    /// its open file description until the process execs. A duplicate
    /// descriptor stands in for that child's copy: dropping the lock lets
    /// the earlier install or the next operation take it anyway.
    #[test]
    fn a_dropped_legacy_lease_is_free_while_a_starting_process_shares_it() {
        let source = tempfile::tempdir().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        fs::write(source.path().join(".setup.lock"), b"").unwrap();
        let (lock, _) = lock_existing(source.path(), uid).unwrap();
        let shared = lock.file().try_clone().unwrap();
        drop(lock);
        assert!(lock_existing(source.path(), uid).is_ok());
        drop(shared);
    }

    #[test]
    fn legacy_control_key_allows_optional_auth_and_redacts_invalid_settings() {
        use serde_json::json;
        let source = tempfile::tempdir().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let base = source.path().join("omlx");
        fs::create_dir(&base).unwrap();
        let settings = base.join("settings.json");
        for auth in [json!(null), json!({}), json!({"api_key": null})] {
            let bytes = json!({"server": {"host": "127.0.0.1", "port": PORT}, "auth": auth});
            fs::write(&settings, bytes.to_string()).unwrap();
            assert_eq!(legacy_api_key(source.path(), uid).unwrap(), None);
        }
        let bytes = json!({"server": {"host": "127.0.0.1", "port": PORT}, "auth": {"api_key": "fixture-key"}}).to_string();
        fs::write(&settings, &bytes).unwrap();
        let loaded = legacy_api_key(source.path(), uid).unwrap();
        assert_eq!(loaded.as_deref(), Some("fixture-key"));
        let wrong_address = json!({"server": {"host": "0.0.0.0", "port": PORT}});
        fs::write(&settings, wrong_address.to_string()).unwrap();
        assert_eq!(
            legacy_api_key(source.path(), uid).unwrap_err().to_string(),
            "service ownership check failed: service of your previous setup: oMLX settings do not use the legacy loopback address"
        );
        fs::write(&settings, b"fixture-key").unwrap();
        assert!(
            !legacy_api_key(source.path(), uid)
                .unwrap_err()
                .to_string()
                .contains("fixture-key")
        );
    }
}
