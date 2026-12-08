use clap::{Args, Subcommand, builder::PossibleValuesParser};
use quip_models::{
    catalog::{
        CatalogEntry, DEFAULT_MODEL_ID, MODEL_CATALOG, catalog_entry, mac_download_manifest,
    },
    download::DownloadError,
};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub(crate) enum ModelAction {
    /// Download a pinned Mac model into a private staging directory.
    Download(ModelDownload),
}

#[derive(Args)]
pub(crate) struct ModelDownload {
    /// Mac model variant to download.
    #[arg(long, default_value = DEFAULT_MODEL_ID,
          value_parser = PossibleValuesParser::new(MODEL_CATALOG.map(|entry| entry.id)))]
    model: String,
    /// Directory reserved for this model. Reuse it to resume an interrupted download.
    #[arg(long, value_name = "DIRECTORY")]
    destination: PathBuf,
}

pub(crate) async fn run(action: &ModelAction) -> Result<(), DownloadError> {
    let ModelAction::Download(args) = action;
    let entry = catalog_entry(&args.model)
        .ok_or(DownloadError::InvalidManifest("unknown Mac model variant"))?;
    download_mac_model(entry, &args.destination).await
}

pub(crate) async fn download_mac_model(
    entry: &CatalogEntry,
    destination: &Path,
) -> Result<(), DownloadError> {
    let manifest = mac_download_manifest(entry)?;
    crate::asset_download::run(&manifest, destination, entry.name).await?;
    println!("Model files ready in {}", destination.display());
    Ok(())
}
