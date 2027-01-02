use super::{
    CASCADE_ID, CatalogEntry, ModelVariant, PinnedArtifact, generation,
    quant::{QuantFormat, QuantTier, TierFile, TierFileRole},
};
use crate::download::{Artifact, ArtifactManifest, DownloadError};
use reqwest::Url;
use serde::Deserialize;
use std::collections::BTreeMap;

// The pinned Hugging Face trees supply lengths and LFS SHA-256 object IDs.
// For ordinary Git blobs, the SHA-256 is over pinned resolver bytes verified
// against the length and Git blob ID in the tree. Cascade uses the engine's
// native implementation, so its snapshot excludes both Python modules.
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
    mlx_tier(entry, MAC_TIER_ID, 8, files)
}

pub(super) const fn mlx_tier(
    entry: &CatalogEntry,
    id: &'static str,
    bits: u8,
    files: &'static [TierFile],
) -> QuantTier {
    QuantTier {
        id,
        format: QuantFormat::MlxBits {
            bits,
            recipe: Some(id),
        },
        quality_rank: 1,
        files,
        pins: Some(entry.mac_artifact),
    }
}

pub(super) const fn snapshot(path: &'static str, size: u64) -> TierFile {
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
    &super::ABLITERATED,
    &[snapshot(
        "Qwen4-35B-A3B-Uncensored-oQ8e-mtp",
        62_059_353_720,
    )],
)];
const STANDARD_MAC: [QuantTier; 1] = [mac_tier(
    &super::STANDARD,
    &[snapshot("Qwen4-35B-A3B-oQ8e-mtp", 62_059_354_716)],
)];
const CASCADE_MAC: [QuantTier; 1] = [mac_tier(
    &super::CASCADE,
    &[snapshot(
        "Nemotron-Labs-Cascade-3-30B-A3B-oQ8e",
        33_577_311_657,
    )],
)];

/// The MLX snapshot for this model, backed by [`mac_download_manifest`].
pub fn mac_ladder(entry: &CatalogEntry) -> &'static [QuantTier] {
    if let Some(ladder) = super::generation::ladder(entry.id) {
        return ladder;
    }
    if entry.id == CASCADE_ID {
        return &CASCADE_MAC;
    }
    match entry.variant {
        ModelVariant::Abliterated => &ABLITERATED_MAC,
        ModelVariant::Standard => &STANDARD_MAC,
    }
}

/// The embedded snapshot of `entry`'s Mac pin. A snapshot of another
/// repository or revision is refused.
fn pinned_snapshot(entry: &CatalogEntry) -> Result<Snapshot<'static>, DownloadError> {
    let mut snapshots: BTreeMap<&str, Snapshot<'static>> = serde_json::from_str(SNAPSHOTS)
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
    Ok(snapshot)
}

/// One file of [`CatalogEntry::mac_remote_code`] as the entry's Mac
/// snapshot pins it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteCodePin {
    /// Its path in the snapshot.
    pub path: &'static str,
    pub size: u64,
    /// Lowercase hex.
    pub sha256: &'static str,
}

/// The pins of `entry`'s reviewed remote code, in its listed order, from
/// the embedded snapshot of the catalog's revision. A listed path the
/// snapshot does not pin is refused, so no reviewed file goes unpinned.
pub fn mac_remote_code_pins(entry: &CatalogEntry) -> Result<Vec<RemoteCodePin>, DownloadError> {
    let snapshot = pinned_snapshot(entry)?;
    entry
        .mac_remote_code
        .iter()
        .map(|path| {
            snapshot
                .files
                .iter()
                .find(|file| file.path == *path)
                .map(|file| RemoteCodePin {
                    path: file.path,
                    size: file.size,
                    sha256: file.sha256,
                })
                .ok_or(DownloadError::InvalidManifest(
                    "the Mac snapshot does not pin every reviewed remote-code file",
                ))
        })
        .collect()
}

// Both Muse QAD targets share one separately verified companion. Updating
// a target or adding the drafter must leave the other receipt valid.
const DFLASH: PinnedArtifact = PinnedArtifact {
    repository: "seudonym/Muse-Glimmer-1.5-30B-QAT-INT4-DFlash2-MLX-4bit",
    revision: "edab32ff17ed299d8ef0455c87f4a1867ac79a9f",
    directory: Some("Muse-Glimmer-1.5-30B-QAT-INT4-DFlash2-MLX-4bit"),
};

/// Download size including the configuration and license files.
pub const MAC_DFLASH_BYTES: u64 = 1_870_241_912;

/// The QAT INT4 companion with BF16 scales applies only to the two
/// reviewed QAD targets. The plain Uncensored build has different weights.
pub fn mac_dflash(entry: &CatalogEntry) -> Option<PinnedArtifact> {
    (*entry == generation::MUSE_STANDARD || *entry == generation::MUSE_QAD).then_some(DFLASH)
}

/// The weight digest matches both the pinned LFS object and the publisher's
/// checksum list. Omit the conversion script and all other repository code.
pub fn mac_dflash_manifest() -> Result<ArtifactManifest, DownloadError> {
    manifest(
        DFLASH,
        [
            SnapshotFile {
                path: "LICENSE",
                size: 11_358,
                sha256: "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30",
            },
            SnapshotFile {
                path: "USAGE_POLICY.md",
                size: 5_238,
                sha256: "d04f6dc1bba1bdef906c089b0e1b773dbdcc2189165f8ee776ba8f54081056af",
            },
            SnapshotFile {
                path: "config.json",
                size: 1_345,
                sha256: "4e66a9ed2160bfbbbf13b582c80a3262d859effe35cd4ec01aca1f1fa9eb17c5",
            },
            SnapshotFile {
                path: "model.safetensors",
                size: 1_870_223_971,
                sha256: "d2093dd69a3d4150b9b879321303320604ec0844db907b2812658c35f7fd382e",
            },
        ],
    )
}

/// Build the verified-download manifest for the selected Mac catalog entry.
/// Every URL uses the catalog's immutable revision.
pub fn mac_download_manifest(entry: &CatalogEntry) -> Result<ArtifactManifest, DownloadError> {
    manifest(entry.mac_artifact, pinned_snapshot(entry)?.files)
}

fn manifest(
    pin: PinnedArtifact,
    files: impl IntoIterator<Item = SnapshotFile<'static>>,
) -> Result<ArtifactManifest, DownloadError> {
    let mut base = Url::parse("https://huggingface.co").expect("constant download origin");
    base.path_segments_mut()
        .expect("HTTPS supports path segments")
        .extend(pin.repository.split('/').chain(["resolve", pin.revision]));
    let artifacts = files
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
    use crate::catalog::{MODEL_CATALOG, catalog_entry};

    #[test]
    fn only_the_two_pinned_muse_qad_targets_share_the_mac_drafter() {
        let mut recipients = Vec::new();
        for entry in MODEL_CATALOG {
            if let Some(pin) = mac_dflash(entry) {
                recipients.push(entry.id);
                assert_eq!(pin, DFLASH);
                assert_ne!(pin.directory, entry.mac_artifact.directory);
                assert_ne!(pin.revision, entry.mac_artifact.revision);
                let mut changed = *entry;
                changed.mac_artifact.revision = "other";
                assert_eq!(mac_dflash(&changed), None);
            }
        }
        assert_eq!(
            recipients,
            [
                "muse-glimmer-1-5-standard",
                "muse-glimmer-1-5-qad-abliterated"
            ]
        );
    }

    #[test]
    fn mac_drafter_has_its_own_verified_weights_and_no_repository_code() {
        let manifest = mac_dflash_manifest().unwrap();
        assert_eq!(manifest.total_bytes(), MAC_DFLASH_BYTES);
        let files = manifest.artifacts();
        assert_eq!(
            files.iter().map(Artifact::path).collect::<Vec<_>>(),
            [
                "LICENSE",
                "USAGE_POLICY.md",
                "config.json",
                "model.safetensors"
            ]
        );
        assert_eq!(files[3].size(), 1_870_223_971);
        assert_eq!(
            files[3].sha256(),
            "d2093dd69a3d4150b9b879321303320604ec0844db907b2812658c35f7fd382e"
        );
    }

    #[test]
    fn both_qwen_mac_snapshots_include_all_weights_and_runtime_files() {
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
    fn cascade_mac_uses_a_native_tokenizer_without_repository_code() {
        let entry = catalog_entry(CASCADE_ID).unwrap();
        let manifest = mac_download_manifest(entry).unwrap();
        let tier = &mac_ladder(entry)[0];
        assert_eq!(manifest.total_bytes(), 33_577_311_657);
        assert_eq!(tier.total_bytes(), manifest.total_bytes());
        assert_eq!(Some(tier.files[0].path), entry.mac_artifact.directory);
        assert!(mac_remote_code_pins(entry).unwrap().is_empty());
        let files = manifest.artifacts();
        assert_eq!(files.len(), 17);
        assert!(!files.iter().any(|file| file.path().ends_with(".py")));
        for path in (1..=7)
            .map(|shard| format!("model-{shard:05}-of-00007.safetensors"))
            .chain(
                [
                    "config.json",
                    "model.safetensors.index.json",
                    "tokenizer.json",
                    "tokenizer_config.json",
                    "chat_template.jinja",
                ]
                .into_iter()
                .map(str::to_owned),
            )
        {
            assert!(files.iter().any(|file| file.path() == path), "{path}");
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
        assert!(matches!(
            mac_remote_code_pins(&entry),
            Err(DownloadError::InvalidManifest(_))
        ));
    }

    /// Reviewed code is pinned by the snapshot or refused, and an entry that
    /// lists none has none.
    #[test]
    fn remote_code_pins_come_only_from_the_snapshot() {
        let mut entry = MODEL_CATALOG[1];
        entry.mac_remote_code = &["tokenization_qwen4.py", "unreviewed.py"];
        assert!(matches!(
            mac_remote_code_pins(&entry),
            Err(DownloadError::InvalidManifest(_))
        ));
        entry.mac_remote_code = &["tokenization_qwen4.py"];
        let pins = mac_remote_code_pins(&entry).unwrap();
        assert_eq!(
            pins,
            [RemoteCodePin {
                path: "tokenization_qwen4.py",
                size: 14_766,
                sha256: pins[0].sha256,
            }]
        );
        assert_eq!(pins[0].sha256.len(), 64);
        entry.mac_remote_code = &[];
        assert!(mac_remote_code_pins(&entry).unwrap().is_empty());
    }
}
