//! Service-side evidence for the same installed binary on both ends.
//! Used by private review and its isolated fixtures.
use super::*;

#[derive(PartialEq, Eq)]
pub struct InstalledClient {
    server: InstalledDaemon,
    peer: ProcessIdentity,
}

fn rejected() -> ServiceError {
    ServiceError::Ownership("could not verify the installed client process".into())
}

fn require_peer(peer: &ProcessIdentity, inspector: &impl ProcessInspector) -> ServiceResult<()> {
    if peer.pid == 0
        || peer.pid == std::process::id()
        || i32::try_from(peer.pid).is_err()
        || peer.start_identity.is_empty()
        || peer.boot_identity.is_empty()
        || inspector
            .identity(peer.pid)
            .map_err(|_| rejected())?
            .as_ref()
            != Some(peer)
    {
        return Err(rejected());
    }
    Ok(())
}

impl InstalledClient {
    /// Only the daemon may call this. Supply its own fresh lifecycle state
    /// and the original same-user socket's kernel-derived identity. Repeat
    /// the socket, tool, foreground and admission checks after every await.
    /// Reverify fully and compare the evidence before a sensitive transfer.
    pub async fn verify(
        paths: &RuntimePaths,
        peer: &ProcessIdentity,
        local: &LifecycleStatus,
    ) -> ServiceResult<Self> {
        Self::verify_with(paths, peer, local, Arc::new(SystemCommandRunner)).await
    }

    pub(crate) async fn verify_with(
        paths: &RuntimePaths,
        peer: &ProcessIdentity,
        local: &LifecycleStatus,
        runner: Arc<dyn CommandRunner>,
    ) -> ServiceResult<Self> {
        let pid = std::process::id();
        // update_busy describes work delaying an update, including our
        // own admission guard. The settled owner and update queue checks
        // below reject actual updates, including an unpublished cutover.
        if !eligible(paths, pid, local) {
            return Err(rejected());
        }
        require_peer(peer, &SystemInspector::default())?;
        // Only the server PID belongs to the installed service. Hash the
        // selected private file once, then require the client to map it.
        let server = InstalledDaemon::verify_with(paths, pid, local, runner).await?;
        let evidence = Self {
            server,
            peer: peer.clone(),
        };
        evidence.recheck(paths, peer, local).await?;
        Ok(evidence)
    }

    /// Refresh both identities, the settled installation and the mapping.
    /// Skips the hash and service-manager query. Darwin still requires a
    /// bounded text-mapping query. Discard the witness on any failure.
    pub async fn recheck(
        &self,
        paths: &RuntimePaths,
        peer: &ProcessIdentity,
        local: &LifecycleStatus,
    ) -> ServiceResult<()> {
        if self.peer != *peer
            || self.server.process.boot_identity != peer.boot_identity
            || self.server.daemon != local.identity
            || self.server.generation != local.generation
            || !eligible(paths, std::process::id(), local)
        {
            return Err(rejected());
        }
        let inspector = SystemInspector::default();
        require_peer(peer, &inspector)?;
        #[cfg(target_os = "macos")]
        {
            let executable = &self.server.daemon.executable;
            require_pidpath(peer.pid, executable)?;
            self.server
                .image
                .check_mapping(peer.pid, executable)
                .await
                .map_err(|_| rejected())?;
        }
        let paths = paths.clone();
        let daemon = local.identity.clone();
        let generation = local.generation;
        let observed = tokio::task::spawn_blocking(move || {
            InstalledDaemon::observe(&paths, &daemon, generation).map(|(server, _, _)| server)
        })
        .await
        .map_err(|_| rejected())??;
        // Includes the service generation, full registration and image
        // stamp. Reinstalling the same bytes cannot refresh an old witness.
        if self.server != observed {
            return Err(rejected());
        }
        #[cfg(target_os = "linux")]
        require_linux_mapping(Path::new("/proc"), peer.pid, &observed)?;
        #[cfg(target_os = "macos")]
        require_pidpath(peer.pid, &observed.daemon.executable)?;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        return Err(rejected());
        require_peer(peer, &inspector)
    }
}

#[cfg(target_os = "linux")]
fn require_linux_mapping(root: &Path, pid: u32, server: &InstalledDaemon) -> ServiceResult<()> {
    let task = root.join(pid.to_string());
    let exe = task.join("exe");
    let uid = server.owner.identity.uid;
    let mapped = std::fs::metadata(&exe).map_err(|_| rejected())?;
    let selected = &server.daemon.executable;
    if std::fs::metadata(task).map_err(|_| rejected())?.uid() != uid
        || std::fs::read_link(&exe).map_err(|_| rejected())? != *selected
        || !mapped.is_file()
        || mapped.mode() & 0o7777 != 0o700
        || mapped.uid() != uid
        || mapped.nlink() != 1
        || Image::from_metadata(&mapped) != server.image
        || Image::from_metadata(&std::fs::symlink_metadata(selected).map_err(|_| rejected())?)
            != server.image
        || Image::from_metadata(&std::fs::metadata(exe).map_err(|_| rejected())?) != server.image
    {
        return Err(rejected());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn require_pidpath(pid: u32, executable: &Path) -> ServiceResult<()> {
    let raw = i32::try_from(pid).map_err(|_| rejected())?;
    let path = libproc::proc_pid::pidpath(raw).map_err(|_| rejected())?;
    if Path::new(&path) != executable {
        return Err(rejected());
    }
    Ok(())
}

#[cfg(test)]
pub(in crate::service) mod tests;
