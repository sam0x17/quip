use clap::Subcommand;
use std::{io::Write, path::PathBuf};
use strapon_runtime::migration::{InventoryLimits, QwenPiSource};

#[derive(Subcommand)]
pub enum MigrationAction {
    /// List the chats, settings files, and model directories available for import.
    Inventory {
        /// Override the source qwen-pi runtime directory.
        #[arg(long)]
        source_runtime: Option<PathBuf>,
        /// Override the source qwen-pi configuration directory.
        #[arg(long)]
        source_config: Option<PathBuf>,
    },
}

pub fn run(action: &MigrationAction) -> Result<(), Box<dyn std::error::Error>> {
    let MigrationAction::Inventory {
        source_runtime,
        source_config,
    } = action;
    let source =
        QwenPiSource::from_environment(source_runtime.as_deref(), source_config.as_deref())?;
    let inventory = source.inventory(InventoryLimits::default())?;
    let mut output = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut output, &inventory)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}
