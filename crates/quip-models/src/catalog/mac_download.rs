use super::CatalogEntry;
use crate::download::{Artifact, ArtifactManifest, DownloadError};
use reqwest::Url;
use serde::Deserialize;
use std::collections::BTreeMap;

// The pinned Hugging Face trees supply lengths and LFS SHA-256 object IDs.
// For ordinary Git blobs, the SHA-256 is over pinned resolver bytes verified
// against the length and Git blob ID in the tree.
const SNAPSHOTS: &str = include_str!("mac_snapshots.json");

#[derive(Deserialize)]
struct Snapshot<'a> {
    repository: &'a str,
    revision: &'a str,
    #[serde(borrow)]
    files: Vec<SnapshotFile<'a>>,
}

#[derive(Deserialize)]
struct SnapshotFile<'a> {
    path: &'a str,
    size: u64,
    sha256: &'a str,
}

/// Build the verified-download manifest for the selected Mac catalog entry.
/// Every URL uses the catalog's immutable revision.
pub fn mac_download_manifest(entry: &CatalogEntry) -> Result<ArtifactManifest, DownloadError> {
    let mut snapshots: BTreeMap<&str, Snapshot<'_>> = serde_json::from_str(SNAPSHOTS)
        .map_err(|_| DownloadError::InvalidManifest("embedded Mac snapshot metadata is invalid"))?;
    let snapshot = snapshots
        .remove(entry.id)
        .ok_or(DownloadError::InvalidManifest(
            "Mac snapshot metadata is missing for this model",
        ))?;
    let pin = entry.mac_artifact;
    if snapshot.repository != pin.repository || snapshot.revision != pin.revision {
        return Err(DownloadError::InvalidManifest(
            "embedded Mac snapshot differs from the catalog pin",
        ));
    }

    let mut base = Url::parse("https://huggingface.co").expect("constant download origin");
    base.path_segments_mut()
        .expect("HTTPS supports path segments")
        .extend(pin.repository.split('/').chain(["resolve", pin.revision]));
    let artifacts = snapshot
        .files
        .into_iter()
        .map(|file| {
            let mut url = base.clone();
            url.path_segments_mut()
                .expect("HTTPS supports path segments")
                .extend(file.path.split('/'));
            Artifact::new(file.path, url.as_str(), file.size, file.sha256)
        })
        .collect::<Result<Vec<_>, _>>()?;
    ArtifactManifest::new(pin.revision, artifacts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::MODEL_CATALOG;

    #[test]
    fn both_pinned_mac_snapshots_include_all_weights_and_runtime_files() {
        for (entry, bytes) in MODEL_CATALOG.iter().zip([62_059_353_720, 62_059_354_716]) {
            let manifest = mac_download_manifest(entry).unwrap();
            assert_eq!(manifest.total_bytes(), bytes);
            let files = manifest.artifacts();
            assert_eq!(files.len(), 28);
            for path in (1..=13)
                .map(|shard| format!("model-{shard:05}-of-00013.safetensors"))
                .chain(
                    [
                        "config.json",
                        "model.safetensors.index.json",
                        "tiktoken.model",
                    ]
                    .into_iter()
                    .map(str::to_owned),
                )
            {
                assert!(files.iter().any(|file| file.path() == path), "{path}");
            }
        }
    }

    #[test]
    fn refuses_metadata_from_a_different_revision() {
        let mut entry = MODEL_CATALOG[0];
        entry.mac_artifact.revision = "different-revision";
        assert!(matches!(
            mac_download_manifest(&entry),
            Err(DownloadError::InvalidManifest(_))
        ));
    }
}
