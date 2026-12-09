//! Apply an approved binary to the user service and its PATH entry.

use clap::Args;
use quip_runtime::{
    RuntimePaths,
    service::{ServiceError, ServiceManager, ServiceSpec, ServiceStatus, SystemCommandRunner},
    update_queue::{UpdateQueue, UpdateQueueError},
};
use std::{
    fs::{self, File, Metadata},
    io::{self, Read},
    os::unix::fs::{MetadataExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub(crate) struct UpdateArgs {
    /// Stage this locally built, verified executable.
    #[arg(long, requires = "sha256")]
    from_binary: Option<PathBuf>,
    /// Required SHA-256 of the candidate binary.
    #[arg(long, requires = "from_binary")]
    sha256: Option<String>,
    /// Override the installed quip command found on PATH.
    #[arg(long)]
    install_path: Option<PathBuf>,
    /// Wait for an active turn to finish before applying the update.
    #[arg(long)]
    wait: bool,
}

pub(crate) async fn run(paths: RuntimePaths, options: UpdateArgs) -> Result<()> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is unset; a user service needs its home directory")?;
    let queue = UpdateQueue::open(&paths)?.ok_or("install a Quip user service before updating")?;
    let running_cli = manager(&paths, &home, std::env::current_exe()?)?;
    let before = running_cli.status().await?;
    if !before.installed {
        return Err("install a Quip user service before updating".into());
    }
    if let (Some(binary), Some(sha256)) = (options.from_binary, options.sha256) {
        let destination = match &options.install_path {
            Some(path) => path.clone(),
            None => default_install_entry(&home)?,
        };
        let install_path = install_entry(&destination, &paths.config)?;
        verify_destination(&install_path, &before)?;
        let source = manager(&paths, &home, binary)?;
        queue.stage_for_install(queue.stamp()?, &sha256, Some(&install_path), |digest| {
            source.stage_update(digest)
        })?;
    }
    loop {
        match apply(
            &queue,
            &running_cli,
            &paths,
            &home,
            options.install_path.as_deref(),
        )
        .await
        {
            Ok(Some(status)) => {
                println!("{}", serde_json::to_string_pretty(&status)?);
                return Ok(());
            }
            Ok(None) => {
                println!("{{\"state\":\"up_to_date\"}}");
                return Ok(());
            }
            Err(error) if busy(error.as_ref()) && options.wait => {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    signal = tokio::signal::ctrl_c() => {
                        signal?;
                        return Err("update is queued for the next attempt".into());
                    }
                }
            }
            Err(error) if busy(error.as_ref()) => {
                println!("{{\"state\":\"queued\",\"reason\":\"busy\"}}");
                return Ok(());
            }
            Err(error) => return Err(error),
        }
    }
}

fn manager(paths: &RuntimePaths, home: &Path, executable: PathBuf) -> Result<ServiceManager> {
    Ok(ServiceManager::new(
        ServiceSpec::for_current_user(paths.clone(), executable, home.to_owned())?,
        Arc::new(SystemCommandRunner),
    )?)
}

async fn apply(
    queue: &UpdateQueue,
    installed: &ServiceManager,
    paths: &RuntimePaths,
    home: &Path,
    requested_path: Option<&Path>,
) -> Result<Option<ServiceStatus>> {
    let Some(claim) = queue.claim(|digest| installed.staged_update(digest))? else {
        return Ok(None);
    };
    let queued = claim.candidate().install_path.as_deref();
    // A queue created by an older CLI used ~/.local/bin/quip unless the caller
    // supplied --install-path. Its record does not identify the command.
    let legacy = home.join(".local/bin/quip");
    let destination = install_entry(requested_path.or(queued).unwrap_or(&legacy), &paths.config)?;
    if queued.is_some_and(|path| path != destination) {
        return Err("the requested PATH entry differs from the queued update".into());
    }
    let before = installed.status().await?;
    let entry = verify_destination(&destination, &before)?;
    let candidate = &claim.candidate().executable;
    let status = manager(paths, home, candidate.clone())?.update().await?;
    if status.pending.is_some() || status.executable.as_ref() != Some(candidate) {
        return Err("service did not activate the queued executable".into());
    }
    publish(&destination, candidate, entry.as_ref())?;
    claim.complete()?;
    Ok(Some(status))
}

fn busy(error: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        error.downcast_ref::<ServiceError>(),
        Some(ServiceError::Busy(_))
    ) || matches!(
        error.downcast_ref::<UpdateQueueError>(),
        Some(UpdateQueueError::Busy | UpdateQueueError::Service(ServiceError::Busy(_)))
    )
}

fn default_install_entry(home: &Path) -> io::Result<PathBuf> {
    let search = std::env::var_os("PATH");
    let cargo_root = std::env::var_os("CARGO_INSTALL_ROOT")
        .or_else(|| std::env::var_os("CARGO_HOME"))
        .map_or_else(|| home.join(".cargo"), PathBuf::from);
    let local = home.join(".local/bin/quip");
    let path = search
        .as_deref()
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join("quip"))
        .chain([cargo_root.join("bin/quip"), local.clone()])
        .find(|path| {
            path.is_file() && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
        })
        .unwrap_or(local);
    std::path::absolute(path)
}

fn install_entry(path: &Path, config: &Path) -> Result<PathBuf> {
    if !path.is_absolute() || path.file_name().is_none() {
        return Err("the Quip PATH entry must be an absolute file path".into());
    }
    // Preserve the launcher symlink itself and bind a queued approval to its
    // directory even if PATH or a symlink in a parent directory changes.
    let parent = path
        .parent()
        .expect("absolute file path has a parent")
        .canonicalize()?;
    if parent.starts_with(config.canonicalize()?.join("service/bin")) {
        return Err("choose a PATH entry outside the service generation store".into());
    }
    Ok(parent.join(path.file_name().expect("checked above")))
}

fn verify_destination(path: &Path, status: &ServiceStatus) -> Result<Option<Metadata>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    for executable in [&status.executable, &status.previous_executable]
        .into_iter()
        .flatten()
    {
        let expected = fs::metadata(executable)?;
        if metadata.uid() != expected.uid() {
            continue;
        }
        if metadata.is_symlink() && fs::canonicalize(path)? == *executable {
            return Ok(Some(metadata));
        }
        if metadata.is_file()
            && metadata.len() == expected.len()
            && files_match(path, executable, expected.len())?
        {
            return Ok(Some(metadata));
        }
    }
    Err("the Quip PATH entry does not match this service's installed binary".into())
}

fn files_match(left: &Path, right: &Path, length: u64) -> io::Result<bool> {
    let (mut left, mut right) = (File::open(left)?, File::open(right)?);
    let (mut a, mut b) = ([0; 16 * 1024], [0; 16 * 1024]);
    let mut remaining = length;
    while remaining > 0 {
        let read = remaining.min(a.len() as u64) as usize;
        left.read_exact(&mut a[..read])?;
        right.read_exact(&mut b[..read])?;
        if a[..read] != b[..read] {
            return Ok(false);
        }
        remaining -= read as u64;
    }
    Ok(left.read(&mut a[..1])? == 0 && right.read(&mut b[..1])? == 0)
}

fn publish(path: &Path, candidate: &Path, before: Option<&Metadata>) -> Result<()> {
    let directory = path
        .parent()
        .ok_or("Quip PATH entry has no parent directory")?;
    let Some(before) = before else {
        symlink(candidate, path)?;
        File::open(directory)?.sync_all()?;
        return Ok(());
    };
    let temporary = tempfile::Builder::new()
        .prefix(".quip-update-")
        .tempdir_in(directory)?;
    let staged = temporary.path().join("quip");
    symlink(candidate, &staged)?;
    let current = match fs::symlink_metadata(path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let identity = |metadata: &Metadata| {
        (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    };
    if Some(identity(before)) != current.as_ref().map(identity) {
        return Err("the Quip PATH entry changed while the daemon was updating".into());
    }
    fs::rename(staged, path)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_publication_refuses_a_path_replaced_during_service_activation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("quip");
        let candidate = directory.path().join("candidate");
        fs::write(&path, "installed").unwrap();
        let before = fs::symlink_metadata(&path).unwrap();
        let replacement = directory.path().join("replacement");
        fs::write(&replacement, "unrelated").unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(publish(&path, &candidate, Some(&before)).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "unrelated");
        assert!(publish(&path, &candidate, None).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "unrelated");
    }
}
