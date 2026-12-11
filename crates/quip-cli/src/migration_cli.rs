use clap::{Args, Subcommand};
use quip_runtime::{
    RuntimePaths,
    migration::{
        ImportSessionRequest, InventoryLimits, LegacySource, bind_imported_session,
        list_imported_branches, reconvert_imported_session, shown_source_identity,
        stored_source_identity, write_imported_jsonl,
    },
};
use quip_types::{CommandId, Revision, SessionId};
use serde_json::Value;
use std::{io::Write, path::PathBuf};

#[derive(Subcommand)]
pub enum MigrationAction {
    /// List the chats, settings files, and model directories available for import.
    Inventory(SourceArgs),
    /// Stop Quip and restore the service of your previous setup recorded during cutover.
    Rollback,
    /// Import one reviewed version 3 session while the destination daemon is stopped.
    ImportSession {
        #[command(flatten)]
        source: SourceArgs,
        /// A path from the inventory, relative to the sessions folder in the source runtime.
        path: PathBuf,
        /// The session SHA-256 from the inventory.
        #[arg(long)]
        sha256: String,
        /// Required to add a different digest to a previously imported session.
        #[arg(long)]
        expected_revision: Option<Revision>,
        /// Override the working directory for the first import.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Reuse the same command ID if the prior acknowledgement was lost.
        #[arg(long)]
        command_id: Option<CommandId>,
    },
    /// Retry a read-only import with a newer converter using Quip's saved source.
    /// Stop the daemon first. The original import revision remains available.
    ReconvertSession { id: SessionId },
    /// Bind a directory and this client's environment to an imported session
    /// while the daemon is stopped. With the daemon running, use
    /// `quip session refresh-env ID --cwd DIR`.
    BindSession {
        id: SessionId,
        /// The session's current metadata revision.
        #[arg(long)]
        expected_revision: Revision,
        /// The working directory for future turns.
        #[arg(long)]
        cwd: PathBuf,
    },
    /// List branch IDs for an import revision while the daemon is stopped.
    Branches {
        /// The source identity from the inventory or an import receipt.
        source_identity: String,
        revision: Revision,
        #[arg(long)]
        after: Option<u64>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Write an import revision's original session JSONL to standard output.
    ExportOriginal {
        /// The source identity from the inventory or an import receipt.
        source_identity: String,
        revision: Revision,
    },
}

#[derive(Args)]
pub struct SourceArgs {
    /// Override the runtime directory of your previous setup.
    #[arg(long)]
    source_runtime: Option<PathBuf>,
    /// Override the configuration directory of your previous setup.
    #[arg(long)]
    source_config: Option<PathBuf>,
}

impl SourceArgs {
    pub(crate) fn resolve(&self) -> std::io::Result<LegacySource> {
        LegacySource::from_environment(
            self.source_runtime.as_deref(),
            self.source_config.as_deref(),
        )
    }
}

pub fn inventory(args: &SourceArgs) -> Result<(), Box<dyn std::error::Error>> {
    output(serde_json::to_value(
        args.resolve()?.inventory(InventoryLimits::default())?,
    )?)
}

pub async fn run(
    paths: RuntimePaths,
    action: MigrationAction,
) -> Result<(), Box<dyn std::error::Error>> {
    output(match action {
        MigrationAction::Inventory(_) => unreachable!("inventory does not resolve a destination"),
        MigrationAction::Rollback => {
            let service = crate::setup_cli::user_service(paths, std::env::current_exe()?)?;
            serde_json::to_value(service.rollback_legacy_cutover().await?)?
        }
        MigrationAction::ImportSession {
            source,
            path,
            sha256,
            expected_revision,
            cwd,
            command_id,
        } => shown_receipt(serde_json::to_value(source.resolve()?.import_session(
            &paths,
            &ImportSessionRequest {
                path: &path,
                sha256: &sha256,
                command_id: command_id.unwrap_or_else(CommandId::new),
                expected_revision,
                cwd_override: cwd.as_deref(),
            },
        )?)?),
        MigrationAction::ReconvertSession { id } => shown_receipt(serde_json::to_value(
            reconvert_imported_session(&paths, id)?,
        )?),
        MigrationAction::BindSession {
            id,
            expected_revision,
            cwd,
        } => serde_json::to_value(bind_imported_session(&paths, id, expected_revision, &cwd)?)?,
        MigrationAction::Branches {
            source_identity,
            revision,
            after,
            limit,
        } => serde_json::to_value(list_imported_branches(
            &paths,
            &stored_source_identity(&source_identity),
            revision,
            after,
            limit,
        )?)?,
        MigrationAction::ExportOriginal {
            source_identity,
            revision,
        } => {
            write_imported_jsonl(
                &paths,
                &stored_source_identity(&source_identity),
                revision,
                &mut std::io::stdout().lock(),
            )?;
            return Ok(());
        }
    })
}

/// An import receipt with its source identity as Quip shows it, which
/// `branches` and `export-original` take.
fn shown_receipt(mut receipt: Value) -> Value {
    if let Some(identity) = receipt.pointer_mut("/revision/source_identity")
        && let Some(stored) = identity.as_str()
    {
        *identity = shown_source_identity(stored).into();
    }
    receipt
}

fn output(value: Value) -> Result<(), Box<dyn std::error::Error>> {
    let mut output = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut output, &value)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}
