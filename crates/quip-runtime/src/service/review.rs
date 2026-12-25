//! Read-only checks for a directly connected, locally installed daemon.
//! Nothing here starts a service, opens a daemon socket or enables a transport.

use super::*;
use crate::{settings::SettingsStore, update_queue::UpdateQueue};
use quip_tools::process::{ProcessInspector, SystemInspector};
use std::os::unix::fs::MetadataExt;

#[cfg(any(test, feature = "native-secrets"))]
pub(super) mod client;

/// Evidence bound to the original local socket's peer, installation and
/// daemon instance. Discard it on disconnect, rebind or a failed check.
#[derive(PartialEq, Eq)]
pub struct InstalledDaemon {
    daemon: DaemonIdentity,
    generation: u64,
    process: ProcessIdentity,
    owner: Manifest,
    image: Image,
}

#[derive(PartialEq, Eq)]
struct Image {
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
}

fn unavailable() -> ServiceError {
    ServiceError::Ownership("could not verify the installed daemon".into())
}

fn eligible(paths: &RuntimePaths, peer_pid: u32, status: &LifecycleStatus) -> bool {
    !paths.is_remote()
        && paths.state.is_absolute()
        && paths.config.is_absolute()
        && peer_pid != 0
        && status.identity.pid == peer_pid
        && !status.identity.instance_id.0.is_nil()
        && status.identity.service_id.is_some()
        && status.admission_open
        // A refused or aborted shutdown leaves its receipt visible
        // after admission reopens. Every preparation advances generation.
        && status.operation.as_ref().map_or(status.generation == 0, |operation| {
            matches!(operation.phase, ShutdownPhase::Refused | ShutdownPhase::Aborted)
                && !operation.ticket.operation_id.0.is_nil()
                && operation.ticket.instance_id == status.identity.instance_id
                && operation.ticket.generation.checked_add(1) == Some(status.generation)
        })
}

fn registration(
    paths: &RuntimePaths,
    layout: &Layout,
    daemon: &DaemonIdentity,
) -> ServiceResult<Manifest> {
    let owner = update::settled_owner(layout)?.ok_or_else(unavailable)?;
    let executable = &owner.current.executable;
    if !owner.current.enabled
        || owner.current.inhibited
        || daemon.service_id.as_deref() != Some(&layout.identity.service_id)
        || daemon.state_dir != layout.identity.state
        || daemon.config_dir != layout.identity.config
        || daemon.executable != *executable
        || update::staged_digest(layout, executable).is_none()
        || !ServiceManager::matches_registration(layout.identity.platform, layout, &owner.current)?
    {
        return Err(unavailable());
    }
    chat_import::require_no_chat_import(layout)?;
    let queue = UpdateQueue::open(paths)
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)?;
    if queue.has_pending().map_err(|_| unavailable())? {
        return Err(unavailable());
    }
    // The daemon records its full identity, including its unpredictable
    // instance ID, independently of the reply on the socket.
    let applied = SettingsStore::open(&layout.identity.config)
        .and_then(|store| store.load_applied(&layout.identity.state))
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)?;
    if applied.daemon != *daemon {
        return Err(unavailable());
    }

    Ok(owner)
}

impl InstalledDaemon {
    /// Verify the original chat socket before accepting private input. The
    /// caller must obtain `peer_pid` from same-user kernel credentials on
    /// that socket and `status` from a fresh inspection on the same socket.
    /// Recheck peer credentials and attachment validity after awaiting.
    /// This hashes an executable. Keep it out of polling and rendering.
    pub async fn verify(
        paths: &RuntimePaths,
        peer_pid: u32,
        status: &LifecycleStatus,
    ) -> ServiceResult<Self> {
        Self::verify_with(paths, peer_pid, status, Arc::new(SystemCommandRunner)).await
    }

    // Keep service-manager I/O replaceable for the isolated process test.
    // Files, process identities and executable mappings always come from
    // the normal OS inspection path.
    async fn verify_with(
        paths: &RuntimePaths,
        peer_pid: u32,
        status: &LifecycleStatus,
        runner: Arc<dyn CommandRunner>,
    ) -> ServiceResult<Self> {
        if !eligible(paths, peer_pid, status) {
            return Err(unavailable());
        }
        let paths = paths.clone();
        let daemon = status.identity.clone();
        let generation = status.generation;
        let (before, mut manager, layout) =
            tokio::task::spawn_blocking(move || Self::observe(&paths, &daemon, generation))
                .await
                .map_err(|_| unavailable())??;

        manager.runner = runner;
        let view = manager.inspect_running(&layout, &before.owner).await?;
        require_manager_pid(&view, &before.daemon)?;
        match manager.spec.platform {
            ServicePlatform::Systemd => view.check_policy(&before.owner, false)?,
            ServicePlatform::Launchd => {
                if view.enabled != Some(true)
                    || view.program.as_ref() != Some(&before.daemon.executable)
                {
                    return Err(unavailable());
                }
                view.check_activation(ServicePlatform::Launchd, &before.owner.current)?;
            }
        }

        #[cfg(target_os = "macos")]
        before
            .image
            .check_mapping(before.process.pid, &before.daemon.executable)
            .await?;
        tokio::task::spawn_blocking(move || {
            before.check_image(&layout)?;
            let (after, _, _) = Self::observe(&manager.spec.paths, &before.daemon, generation)?;
            if before != after {
                return Err(unavailable());
            }
            Ok(before)
        })
        .await
        .map_err(|_| unavailable())?
    }

    /// Repeat the full check on the intended destination immediately
    /// before transfer. Apply the same socket rules as [Self::verify].
    pub async fn recheck(
        &self,
        paths: &RuntimePaths,
        peer_pid: u32,
        status: &LifecycleStatus,
    ) -> ServiceResult<()> {
        if self.daemon != status.identity
            || self.generation != status.generation
            || *self != Self::verify(paths, peer_pid, status).await?
        {
            return Err(unavailable());
        }
        Ok(())
    }

    fn observe(
        paths: &RuntimePaths,
        daemon: &DaemonIdentity,
        generation: u64,
    ) -> ServiceResult<(Self, ServiceManager, Layout)> {
        let process = SystemInspector::default()
            .identity(daemon.pid)?
            .ok_or_else(unavailable)?;
        let candidate = ownership::candidate(paths)?;
        let spec = ServiceSpec {
            platform: ServicePlatform::current(),
            executable: candidate.current.executable.clone(),
            home: candidate.identity.home.clone(),
            paths: paths.clone(),
            uid: rustix::process::geteuid().as_raw(),
        };
        if !spec.home.is_absolute() {
            return Err(unavailable());
        }
        let layout = ownership::paths(&spec, false)?;
        let owner = registration(paths, &layout, daemon)?;
        if owner != candidate {
            return Err(unavailable());
        }
        let executable = &owner.current.executable;
        let manager = ServiceManager::new(spec, Arc::new(SystemCommandRunner))?;
        if manager.spec.executable != *executable {
            return Err(unavailable());
        }
        ownership::owned_directory(&layout.directory.join("bin"), true)?;
        ownership::owned_directory(executable.parent().ok_or_else(unavailable)?, true)?;
        let metadata = std::fs::symlink_metadata(executable)?;
        if !metadata.is_file()
            || metadata.mode() & 0o7777 != 0o700
            || metadata.uid() != layout.identity.uid
            || metadata.nlink() != 1
        {
            return Err(unavailable());
        }
        #[cfg(target_os = "macos")]
        {
            let pid = i32::try_from(daemon.pid).map_err(|_| unavailable())?;
            let path = libproc::proc_pid::pidpath(pid).map_err(|_| unavailable())?;
            if Path::new(&path) != executable.as_path() {
                return Err(unavailable());
            }
        }
        let image = Image::from_metadata(&metadata);
        Ok((
            Self {
                daemon: daemon.clone(),
                generation,
                process,
                owner,
                image,
            },
            manager,
            layout,
        ))
    }

    fn check_image(&self, layout: &Layout) -> ServiceResult<()> {
        let path = &self.daemon.executable;
        let digest = update::staged_digest(layout, path).ok_or_else(unavailable)?;
        #[cfg(target_os = "linux")]
        {
            ownership::verify_process(path, digest, self.process.pid)
        }
        #[cfg(target_os = "macos")]
        {
            ownership::verify_staged_executable(layout, digest).map(|_| ())
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = digest;
            Err(unavailable())
        }
    }
}

impl Image {
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            ctime: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
        }
    }

    // pidpath identifies the main executable. Also require that the
    // process maps the private file whose bytes we hash. Select only this
    // PID, text descriptor and path, and request only numeric identifiers.
    #[cfg(target_os = "macos")]
    async fn check_mapping(&self, process: u32, executable: &Path) -> ServiceResult<()> {
        let pid = process.to_string();
        let mut arguments: Vec<_> = ["-nP", "-a", "-p", &pid, "-d", "txt", "-FpfDi", "--"]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect();
        arguments.push(executable.as_os_str().to_owned());
        let output = SystemCommandRunner
            .run(ManagerCommand {
                program: "/usr/sbin/lsof".into(),
                arguments,
                environment: vec![("LC_ALL".into(), "C".into())],
                working_directory: "/".into(),
                timeout: Duration::from_secs(2),
                max_output_bytes: 4096,
            })
            .await?;
        if output.code != Some(0)
            || !output.stderr.is_empty()
            || !maps_image(&output.stdout, process, self)
        {
            return Err(unavailable());
        }
        Ok(())
    }
}

#[cfg(any(target_os = "macos", test))]
fn maps_image(output: &[u8], pid: u32, image: &Image) -> bool {
    let Ok(fields) = std::str::from_utf8(output) else {
        return false;
    };
    let Some(fields) = fields.strip_suffix('\n') else {
        return false;
    };
    let mut lines = fields.lines();
    let expected_pid = format!("p{pid}");
    let expected_inode = format!("i{}", image.ino);
    lines.next() == Some(expected_pid.as_str())
        && lines.next() == Some("ftxt")
        && lines
            .next()
            .and_then(|field| field.strip_prefix("D0x"))
            .and_then(|hex| u64::from_str_radix(hex, 16).ok())
            == Some(image.dev)
        && lines.next() == Some(expected_inode.as_str())
        && lines.next().is_none()
}

#[cfg(all(
    test,
    feature = "review-fixtures",
    any(target_os = "linux", target_os = "macos")
))]
impl InstalledDaemon {
    pub(crate) async fn verify_mounted(
        paths: &RuntimePaths,
        pid: u32,
        status: &LifecycleStatus,
    ) -> Self {
        let manager = crate::service::mounted::runner(paths, status);
        Self::verify_with(paths, pid, status, manager)
            .await
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_local_live_peer_with_open_admission_is_eligible() {
        let fixture = update::tests::Fixture::new(true).await;
        let mut paths = fixture.manager.spec.paths.clone();
        let mut status = fixture.daemon.inspect().await.unwrap().unwrap();
        let pid = status.identity.pid;
        assert!(eligible(&paths, pid, &status));
        assert!(!eligible(&paths, pid + 1, &status));
        paths.remote = true;
        assert!(!eligible(&paths, pid, &status));
        paths.remote = false;
        status.admission_open = false;
        assert!(!eligible(&paths, pid, &status));
        status.admission_open = true;
        status.operation = Some(ShutdownOperation {
            ticket: ShutdownTicket::new(&status, false),
            phase: ShutdownPhase::Prepared,
            reason: None,
        });
        status.generation += 1;
        assert!(!eligible(&paths, pid, &status));
        status.operation.as_mut().unwrap().phase = ShutdownPhase::Aborted;
        assert!(eligible(&paths, pid, &status));
        status.identity.instance_id = CommandId::new();
        assert!(!eligible(&paths, pid, &status));
    }

    #[tokio::test]
    async fn registration_requires_the_applied_instance_and_no_service_or_queued_update() {
        let fixture = update::tests::Fixture::new(true).await;
        let layout = &fixture.daemon.layout;
        let paths = &fixture.manager.spec.paths;
        let daemon = fixture.daemon.inspect().await.unwrap().unwrap().identity;
        let inspect = |id: &DaemonIdentity| registration(paths, layout, id);
        assert!(inspect(&daemon).is_err());
        SettingsStore::open(&paths.config)
            .unwrap()
            .record_applied(
                &paths.state,
                None,
                &crate::settings::Settings::default(),
                &daemon,
                1,
            )
            .unwrap();
        let owner = inspect(&daemon).unwrap();
        let mut changed = daemon.clone();
        changed.instance_id = CommandId::new();
        assert!(inspect(&changed).is_err());
        changed = daemon.clone();
        changed.state_dir = paths.config.clone();
        assert!(inspect(&changed).is_err());
        let mut pending = owner.clone();
        pending.pending = Some("starting".to_owned());
        ownership::save(layout, &pending).unwrap();
        assert!(inspect(&daemon).is_err());
        ownership::save(layout, &owner).unwrap();
        assert_eq!(inspect(&daemon).unwrap(), owner);
        let digest = update::staged_digest(layout, &daemon.executable).unwrap();
        UpdateQueue::open(paths)
            .unwrap()
            .unwrap()
            .stage_for_install(None, digest, None, |_| Ok(daemon.executable.clone()))
            .unwrap();
        assert!(inspect(&daemon).is_err());
    }

    #[test]
    fn mac_mapping_needs_one_exact_text_file_for_the_expected_process() {
        let image = Image {
            dev: 0x1d,
            ino: 99,
            ctime: 1,
            ctime_nsec: 0,
        };
        let output = "p23\nftxt\nD0x1d\ni99\n";
        assert!(maps_image(output.as_bytes(), 23, &image));
        for invalid in [
            output.replace("p23", "p24"),
            output.replace("ftxt", "f3"),
            output.replace("D0x1d", "D0x2d"),
            output.replace("i99", "i100"),
            output.replace("i99", ""),
            output.trim_end().to_owned(),
            output.repeat(2),
        ] {
            assert!(!maps_image(invalid.as_bytes(), 23, &image));
        }
    }
}
