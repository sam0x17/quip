//! Two-phase, incarnation-bound shutdown. Service-manager inhibition belongs to
//! the controller and must be durable before it commits this protocol.

use crate::{Result, RuntimeError, RuntimePaths};
use quip_types::*;
use rustix::fs::{CWD, Mode, OFlags};
use serde::{Deserialize, Serialize};
#[cfg(feature = "server")]
use std::io::Write;
use std::{
    fs::{self, File},
    io::Read,
    os::unix::fs::MetadataExt,
};

#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
pub(crate) use server::*;

/// What the daemon logs, and `quip doctor` reports, when startup recovery
/// paused `count` goals.
pub fn goals_paused_notice(count: u64) -> String {
    let goals = if count == 1 { "goal" } else { "goals" };
    format!("{count} {goals} paused at startup because goals.resume_after_restart is false")
}

#[cfg(feature = "client")]
async fn request(client: &mut crate::Client, command: LifecycleCommand) -> Result<LifecycleStatus> {
    match client.request(ClientAction::Lifecycle(command)).await? {
        ServerResult::Lifecycle(status) => Ok(status),
        _ => Err(RuntimeError::State(
            "daemon returned an unexpected lifecycle response".into(),
        )),
    }
}

#[cfg(feature = "client")]
pub async fn lifecycle_status(client: &mut crate::Client) -> Result<LifecycleStatus> {
    request(client, LifecycleCommand::Inspect).await
}
#[cfg(feature = "client")]
pub async fn prepare_shutdown(
    client: &mut crate::Client,
    ticket: &ShutdownTicket,
) -> Result<LifecycleStatus> {
    request(
        client,
        LifecycleCommand::Prepare {
            ticket: ticket.clone(),
        },
    )
    .await
}
#[cfg(feature = "client")]
pub async fn commit_shutdown(
    client: &mut crate::Client,
    ticket: &ShutdownTicket,
) -> Result<LifecycleStatus> {
    request(
        client,
        LifecycleCommand::Commit {
            ticket: ticket.clone(),
        },
    )
    .await
}
#[cfg(feature = "client")]
pub async fn abort_shutdown(
    client: &mut crate::Client,
    ticket: &ShutdownTicket,
) -> Result<LifecycleStatus> {
    request(
        client,
        LifecycleCommand::Abort {
            ticket: ticket.clone(),
        },
    )
    .await
}

const RECEIPT_LIMIT: u64 = 64 * 1024;
const RECEIPT_NAME: &str = "shutdown-receipt.json";

#[derive(Serialize, Deserialize)]
pub(crate) struct Receipt {
    version: u32,
    pub(crate) identity: DaemonIdentity,
    pub(crate) operation: ShutdownOperation,
}

/// Resolves a lost response without treating socket EOF as proof of shutdown.
/// Committed means accepted; only Stopped proves task and journal cleanup ended.
pub fn read_shutdown_receipt(
    paths: &RuntimePaths,
    ticket: &ShutdownTicket,
) -> Result<Option<ShutdownOperation>> {
    Ok(receipt_document(paths)?.and_then(|(receipt, _)| {
        (receipt.operation.ticket == *ticket).then_some(receipt.operation)
    }))
}

/// Keep the exact validated bytes for offline abandonment, including a
/// non-final operation that survived a crash before the stopped receipt.
pub(crate) fn receipt_document(paths: &RuntimePaths) -> Result<Option<(Receipt, String)>> {
    let state = fs::canonicalize(&paths.state)?;
    let directory = open_directory(&state)?;
    let Some(file) = open_receipt(&directory)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(RECEIPT_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > RECEIPT_LIMIT {
        return Err(RuntimeError::State(
            "shutdown receipt exceeds its size limit".into(),
        ));
    }
    let receipt: Receipt = serde_json::from_slice(&bytes)?;
    if receipt.version != 1
        || receipt.identity.state_dir != state
        || receipt.identity.config_dir != fs::canonicalize(&paths.config)?
        || receipt.identity.instance_id != receipt.operation.ticket.instance_id
    {
        return Err(RuntimeError::State(
            "shutdown receipt has an invalid owner binding".into(),
        ));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| RuntimeError::State("shutdown receipt is not UTF-8".into()))?;
    Ok(Some((receipt, text)))
}

fn private_metadata(meta: &fs::Metadata, directory: bool) -> Result<()> {
    if meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || (directory && !meta.is_dir())
        || (!directory && (!meta.is_file() || meta.nlink() != 1))
    {
        return Err(RuntimeError::State(
            "shutdown receipt storage must be private and owned by this user".into(),
        ));
    }
    Ok(())
}

fn open_directory(path: &std::path::Path) -> Result<File> {
    let directory = File::from(
        rustix::fs::openat(
            CWD,
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?,
    );
    private_metadata(&directory.metadata()?, true)?;
    Ok(directory)
}

fn open_receipt(directory: &File) -> Result<Option<File>> {
    let descriptor = match rustix::fs::openat(
        directory,
        RECEIPT_NAME,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(descriptor) => descriptor,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(std::io::Error::from(error).into()),
    };
    let file = File::from(descriptor);
    private_metadata(&file.metadata()?, false)?;
    Ok(Some(file))
}

#[cfg(feature = "server")]
pub(crate) fn persist_receipt(
    identity: &DaemonIdentity,
    operation: &ShutdownOperation,
) -> Result<()> {
    persist_receipt_with(identity, operation, File::sync_all)
}

#[cfg(feature = "server")]
fn persist_receipt_with(
    identity: &DaemonIdentity,
    operation: &ShutdownOperation,
    sync_parent: impl FnOnce(&File) -> std::io::Result<()>,
) -> Result<()> {
    let directory = open_directory(&identity.state_dir)?;
    // Validate an existing target without following links or blocking on devices.
    drop(open_receipt(&directory)?);
    let temporary = format!("shutdown.{}.tmp", CommandId::new());
    let result = (|| {
        let mut file = File::from(
            rustix::fs::openat(
                &directory,
                temporary.as_str(),
                OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::from_raw_mode(0o600),
            )
            .map_err(std::io::Error::from)?,
        );
        let bytes = serde_json::to_vec(&Receipt {
            version: 1,
            identity: identity.clone(),
            operation: operation.clone(),
        })?;
        if bytes.len() as u64 > RECEIPT_LIMIT {
            return Err(RuntimeError::State(
                "shutdown receipt exceeds its size limit".into(),
            ));
        }
        file.write_all(&bytes)?;
        file.sync_all()?;
        rustix::fs::renameat(&directory, temporary.as_str(), &directory, RECEIPT_NAME)
            .map_err(std::io::Error::from)?;
        sync_parent(&directory)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = rustix::fs::unlinkat(&directory, temporary.as_str(), rustix::fs::AtFlags::empty());
    }
    result
}
