//! Where a job's files come from and how they verify: the catalog's pins on
//! this platform, or a loopback fixture in tests.

use super::storage::{Installation, installation, model_name, platform_manifest, platform_weights};
use quip_models::{
    catalog::{CatalogEntry, catalog_entry},
    download::{ArtifactManifest, DownloadCancellation, DownloadProgress},
};
use std::path::{Path, PathBuf};

/// A model's files on this platform.
pub(crate) struct ModelPlan {
    pub(crate) entry: &'static CatalogEntry,
    pub(crate) name: String,
    pub(crate) manifest: ArtifactManifest,
}

/// Why the daemon cannot install a model.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PlanError {
    /// No curated model has this ID.
    UnknownModel,
    /// The model exists but this host or build cannot install it; the
    /// sentence says why and what to do instead.
    Unsupported(String),
}

pub(crate) trait ModelSource: Send + Sync + 'static {
    /// The files of `model` on this platform.
    fn plan(&self, model: &str) -> Result<ModelPlan, PlanError>;

    /// The canonical directory of `model` when the files in `directory`
    /// match the receipt under `config`, without reading them.
    fn verified(&self, config: &Path, model: &str, directory: &Path) -> Option<Installation>;

    /// Hash every file of `model` in `directory` against its pin and record
    /// the receipt under `config`. Blocking.
    fn verify(
        &self,
        config: &Path,
        model: &str,
        directory: &Path,
        cancellation: &DownloadCancellation,
        progress: &mut dyn FnMut(DownloadProgress),
    ) -> Result<PathBuf, String>;
}

/// The curated catalog on this platform, as `quip model download` uses it.
pub(crate) struct CatalogSource;

/// Whether Quip manages an engine here, so the service installs models.
fn managed_platform() -> bool {
    cfg!(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))
}

impl ModelSource for CatalogSource {
    fn plan(&self, model: &str) -> Result<ModelPlan, PlanError> {
        let entry = catalog_entry(model).ok_or(PlanError::UnknownModel)?;
        if !managed_platform() {
            return Err(PlanError::Unsupported(format!(
                "Quip manages no inference engine on this platform, so its service installs \
                 no models here; quip model download {model} downloads the files in this \
                 terminal."
            )));
        }
        let manifest = platform_manifest(entry).map_err(|error| {
            PlanError::Unsupported(format!(
                "the pinned files of {model} cannot be used: {error}"
            ))
        })?;
        Ok(ModelPlan {
            entry,
            name: model_name(entry).to_owned(),
            manifest,
        })
    }

    fn verified(&self, config: &Path, model: &str, directory: &Path) -> Option<Installation> {
        let result = installation(config, catalog_entry(model)?, directory)?;
        super::remove::adopt_verified(config, model);
        Some(result)
    }

    fn verify(
        &self,
        config: &Path,
        model: &str,
        directory: &Path,
        cancellation: &DownloadCancellation,
        progress: &mut dyn FnMut(DownloadProgress),
    ) -> Result<PathBuf, String> {
        let path = platform_weights::verify_model_for_setup(
            config,
            model,
            directory,
            cancellation,
            progress,
        )
        .map_err(|error| error.to_string())?;
        super::remove::adopt_verified(config, model);
        Ok(path)
    }
}
