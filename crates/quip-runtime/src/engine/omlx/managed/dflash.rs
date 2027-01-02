//! A Muse companion is shared by the QAD aliases. Its files and receipt
//! live outside every target snapshot, so an upgrade never invalidates a
//! verified installation or changes a chat's stored model ID.
use super::owned_directory;
use crate::engine::verified_model::{self, ModelFormat, ModelPin};
use quip_models::{
    catalog::{PinnedArtifact, mac_dflash_manifest},
    download::{ArtifactManifest, DownloadCancellation, DownloadOptions, Downloader},
};
use quip_tools::native::Cancellation;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Notify;

pub(in crate::engine) struct Companion {
    root: PathBuf,
    weights: PathBuf,
    manifest: ArtifactManifest,
    pin: ModelPin,
}

impl Companion {
    pub(super) fn new(root: &Path, source: PinnedArtifact) -> Option<Self> {
        let root = root.join("muse-dflash");
        let weights = root.join(source.revision);
        let pin = ModelPin {
            model: "muse-glimmer-1-5-dflash-2",
            repository: source.repository,
            revision: source.revision,
            format: ModelFormat::Omlx,
        };
        Some(Self {
            root,
            weights,
            pin,
            manifest: mac_dflash_manifest().ok()?,
        })
    }

    // Only a receipt over the complete, owner-controlled snapshot may
    // supply a local path to oMLX. Reject stale pins and extra weights.
    pub(super) fn ready(&self) -> Option<PathBuf> {
        if self.root.is_symlink() || self.weights.is_symlink() {
            return None;
        }
        verified_model::verified_model_path(&self.root, &self.weights, self.pin, &self.manifest)
            .ok()
    }

    async fn install(self: Arc<Self>, cancel: DownloadCancellation) -> Result<(), &'static str> {
        owned_directory(&self.root).map_err(|_| "private cache unavailable")?;
        owned_directory(&self.weights).map_err(|_| "private weights directory unavailable")?;
        if self.ready().is_some() {
            return Ok(());
        }
        // Preparing a partial cache can hash a large file. Keep it off
        // the request executor and leave space for service state.
        let draft = self.clone();
        let token = cancel.clone();
        tokio::task::spawn_blocking(move || {
            let needed = draft
                .manifest
                .additional_disk_bytes(&draft.weights, &token)
                .map_err(|_| "could not inspect the companion cache")?;
            let available =
                fs2::available_space(&draft.weights).map_err(|_| "could not check disk space")?;
            if available < needed.saturating_add(1024 * 1024 * 1024) {
                return Err("insufficient free disk space");
            }
            Ok(())
        })
        .await
        .map_err(|_| "cache inspection interrupted")??;
        let downloader =
            Downloader::new(DownloadOptions::default()).map_err(|_| "downloader unavailable")?;
        // The regular downloader verifies hashes, locks this destination
        // and resumes partial files after shutdown. No hub code is loaded.
        downloader
            .download(&self.manifest, &self.weights, &cancel, |_| {})
            .await
            .map_err(|_| "could not download or verify the companion")?;
        tokio::task::spawn_blocking(move || {
            if self.weights.is_symlink() || self.root.is_symlink() {
                return Err("private directory changed");
            }
            verified_model::verify_model_for_setup(
                &self.root,
                &self.weights,
                self.pin,
                &self.manifest,
                &verified_model::no_content_check,
                &cancel,
                |_| {},
            )
            .map_err(|_| "companion verification failed")?;
            self.ready().ok_or("companion changed after verification")?;
            Ok(())
        })
        .await
        .map_err(|_| "verification interrupted")?
    }

    /// Never put a network transfer on the service readiness path. Wake
    /// the existing inventory transition only after publishing the receipt.
    /// Its flag belongs to the current generation, never to a successor.
    pub(in crate::engine) fn start(
        self: Arc<Self>,
        revoked: Cancellation,
        ready: Arc<AtomicBool>,
        wake: Arc<Notify>,
    ) {
        tokio::spawn(async move {
            let cancel = DownloadCancellation::new();
            let _guard = cancel.clone().drop_guard();
            tokio::select! {
                biased;
                _ = revoked.cancelled() => {}
                outcome = self.install(cancel) => match outcome {
                    Ok(()) => {
                        ready.store(true, Ordering::Release);
                        wake.notify_one();
                    }
                    Err(reason) => eprintln!("quip: Muse will continue without DFlash-2 ({reason}). Quip will retry on the next engine start."),
                }
            }
        });
    }
}

#[cfg(test)]
mod tests;
