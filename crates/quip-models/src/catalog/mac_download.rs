use super::{
    CatalogEntry, ModelVariant,
    quant::{QuantFormat, QuantTier, TierFile, TierFileRole},
};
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

const MAC_TIER_ID: &str = "oQ8e";

const fn mac_tier(entry: &CatalogEntry, files: &'static [TierFile]) -> QuantTier {
    QuantTier {
        id: MAC_TIER_ID,
        format: QuantFormat::MlxBits {
            bits: 8,
            recipe: Some(MAC_TIER_ID),
        },
        quality_rank: 1,
        files,
        pins: Some(entry.mac_artifact),
    }
}

const fn snapshot(path: &'static str, size: u64) -> TierFile {
    TierFile {
        role: TierFileRole::Snapshot,
        path,
        size,
        // Unified memory: GPU and host share one pool.
        gpu_resident_bytes: None,
        mtp_bytes: 0,
        layer_layout: None,
        sha256: None,
    }
}

const ABLITERATED_MAC: [QuantTier; 1] = [mac_tier(
    &super::MODEL_CATALOG[0],
    &[snapshot(
        "Qwen4-35B-A3B-Uncensored-oQ8e-mtp",
        62_059_353_720,
    )],
)];
const STANDARD_MAC: [QuantTier; 1] = [mac_tier(
    &super::MODEL_CATALOG[1],
    &[snapshot("Qwen4-35B-A3B-oQ8e-mtp", 62_059_354_716)],
)];

/// The Mac quantization ladder: the one pinned 8-bit MLX snapshot (oMLX's
/// `oQ8e` mixed-precision layout). Its file facts match the embedded
/// snapshot metadata [`mac_download_manifest`] reads.
pub fn mac_ladder(entry: &CatalogEntry) -> &'static [QuantTier] {
    match entry.variant {
        ModelVariant::Abliterated => &ABLITERATED_MAC,
        ModelVariant::Standard => &STANDARD_MAC,
    }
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
            let ladder = mac_ladder(entry);
            assert_eq!(ladder[0].total_bytes(), manifest.total_bytes());
            assert_eq!(ladder[0].pins, Some(entry.mac_artifact));
            assert_eq!(Some(ladder[0].files[0].path), entry.mac_artifact.directory);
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
