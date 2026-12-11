//! Files in and out: `export_html` and `export_jsonl`, and the import
//! `switch_session` makes of a file.
//!
//! The daemon stages a transfer per connection, so an export runs on a
//! general connection of its own that closes when it ends. Cancelling one
//! drops that connection, which discards what the daemon staged, and removes
//! the partial file. An import runs on the next chat's control connection,
//! and cancelling it before the chat is created leaves nothing behind.

use super::fields;
use crate::{
    Client, RuntimeError,
    interchange_import::{
        ForeignImportError, ForeignImportOptions, ForeignSource, capture_import_environment,
        commit_foreign_import, discard_import_environment, prepare_foreign_import,
        sniff_transcript, stage_foreign_import,
    },
    rpc::{Shared, commands::Data, daemon_error, requests::Ticket},
    transfer_client,
};
use quip_types::{
    EnvironmentId, ErrorCode, ExternalAgent, FitMode, FitPolicy, SessionExportFormat, SessionId,
    rpc::{RpcError, RpcErrorCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// A transfer failure as an RPC error. The client reads and writes the
/// files, so their problems are the caller's to fix.
fn transfer_error(error: RuntimeError) -> RpcError {
    match error {
        RuntimeError::State(message) => RpcError::invalid_request(message),
        RuntimeError::Io(error) => RpcError::new(RpcErrorCode::Internal, error.to_string()),
        error => daemon_error(error),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Export {
    output_path: Option<String>,
}

/// `export_html` and `export_jsonl`: writes the bound chat to `outputPath`,
/// or to `quip-session-<chat ID>.<format>` in the working directory.
/// Answers the absolute path written.
pub(super) async fn export(
    shared: &Arc<Shared>,
    command: &str,
    record: Value,
) -> Result<Data, RpcError> {
    let Export { output_path } = fields(command, record)?;
    let format = if command == "export_jsonl" {
        SessionExportFormat::Jsonl
    } else {
        SessionExportFormat::Html
    };
    let pool = shared.pool();
    pool.binding.check()?;
    if pool.binding.ephemeral_chat() {
        return Err(RpcError::new(
            RpcErrorCode::Unsupported,
            "An ephemeral chat cannot be exported; the daemon exports saved chats only",
        ));
    }
    let session_id = pool.binding.session_id;
    let path = match output_path.as_deref().map(str::trim) {
        Some(path) if !path.is_empty() => transfer_client::normalize_path(path),
        _ => PathBuf::from(transfer_client::default_export_name(
            &session_id.to_string(),
            format,
        )),
    };
    let path = shared.context.cwd.join(path);
    let mut lease = pool.dedicated().await?;
    let exported = transfer_client::export_session(lease.client(), session_id, format, &path)
        .await
        .map_err(transfer_error)?;
    Ok(Data::Value(
        json!({"path": exported.path.to_string_lossy()}),
    ))
}

/// Imports the file at `path` on `control` and returns its chat, and
/// whether the import created it: a file imported before finds the chat
/// its first import created. Claude Code and Codex transcripts go through
/// the interchange importer; anything else is a Quip export or a session
/// file in the format Quip's session importer reads. The import is
/// submitted, and can no longer be cancelled, once the daemon has the file.
pub(super) async fn import(
    shared: &Shared,
    ticket: &Ticket,
    control: &mut Client,
    path: &Path,
) -> Result<(SessionId, bool), RpcError> {
    let sniffed = {
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || {
            std::fs::canonicalize(&path)
                .ok()
                .and_then(|path| sniff_transcript(&path).ok().flatten())
        })
        .await
        .ok()
        .flatten()
    };
    match sniffed {
        Some(agent) => foreign(shared, ticket, control, path, agent).await,
        None => native(shared, ticket, control, path).await,
    }
}

async fn native(
    shared: &Shared,
    ticket: &Ticket,
    control: &mut Client,
    path: &Path,
) -> Result<(SessionId, bool), RpcError> {
    let preview = transfer_client::stage_import(control, path)
        .await
        .map_err(transfer_error)?;
    // A new chat works where the file says when that exists here, else in
    // the process's working directory.
    let directory =
        preview
            .existing
            .is_none()
            .then(|| match preview.cwd.as_deref().map(Path::new) {
                Some(recorded) if recorded.is_absolute() && recorded.is_dir() => {
                    recorded.to_owned()
                }
                _ => shared.context.cwd.clone(),
            });
    ticket.submit()?;
    let receipt = transfer_client::commit_import(
        control,
        &shared.context.paths,
        &preview,
        directory.as_deref(),
    )
    .await
    .map_err(transfer_error)?;
    Ok((receipt.session.id, receipt.applied))
}

fn foreign_error(error: ForeignImportError) -> RpcError {
    match error {
        ForeignImportError::Runtime(RuntimeError::Remote(error))
            if error.code != ErrorCode::VersionMismatch =>
        {
            error.into()
        }
        ForeignImportError::Runtime(error) => transfer_error(error),
        error if error.is_not_found() => RpcError::new(RpcErrorCode::NotFound, error.to_string()),
        error => RpcError::invalid_request(error.to_string()),
    }
}

/// The environment snapshot a foreign import's chat runs with, removed
/// unless the import creates the chat.
struct Snapshot<'a> {
    shared: &'a Shared,
    id: EnvironmentId,
    keep: bool,
}

impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        if !self.keep {
            let _ = discard_import_environment(&self.shared.context.paths, self.id);
        }
    }
}

async fn foreign(
    shared: &Shared,
    ticket: &Ticket,
    control: &mut Client,
    path: &Path,
    agent: ExternalAgent,
) -> Result<(SessionId, bool), RpcError> {
    let options = ForeignImportOptions {
        agent,
        source: ForeignSource::Path(path.to_owned()),
        cwd: None,
        use_recorded_cwd: false,
        fit: FitMode::Auto,
        policy: FitPolicy::default(),
    };
    let here = shared.context.cwd.clone();
    let upload = tokio::task::spawn_blocking(move || {
        let env = crate::interchange_client::EnvView::from_vars(std::env::vars_os());
        prepare_foreign_import(&env, &options, &here)
    })
    .await
    .map_err(|error| RpcError::new(RpcErrorCode::Internal, error.to_string()))?
    .map_err(foreign_error)?;
    // The snapshot comes first, so its credential values are redacted from
    // the converted history.
    let id = capture_import_environment(&shared.context.paths).map_err(transfer_error)?;
    let mut snapshot = Snapshot {
        shared,
        id,
        keep: false,
    };
    let preview = stage_foreign_import(control, &upload, Some(id))
        .await
        .map_err(foreign_error)?;
    ticket.submit()?;
    let receipt = commit_foreign_import(control, &preview, Some(id))
        .await
        .map_err(foreign_error)?;
    snapshot.keep = receipt.applied;
    Ok((receipt.session.id, receipt.applied))
}
