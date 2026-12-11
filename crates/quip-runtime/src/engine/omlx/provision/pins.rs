use super::ProvisionError;
use quip_models::download::{Artifact, ArtifactManifest};
use serde::Deserialize;
use sha2::{Digest, Sha256};

// Release asset digests come from GitHub's release API. The CPython digest
// also matches the pinned uv download metadata. Index wheels use their release
// hashes from the Python Package Index. Source archives are pinned by full
// commit and SHA-256.
const MAC_PINS: &str = include_str!("macos-aarch64.json");
pub(super) const COMPAT: &str = include_str!("../compat.py");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pins {
    pub uv: Pin,
    pub python: Pin,
    pub wheels: Vec<Pin>,
    pub sources: Vec<Pin>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pin {
    pub name: String,
    pub version: String,
    pub path: String,
    size: u64,
    sha256: String,
    url: String,
    #[serde(default)]
    pub build_only: bool,
}

impl Pins {
    pub fn load() -> Result<Self, ProvisionError> {
        let pins: Self = serde_json::from_str(MAC_PINS)
            .map_err(|_| ProvisionError::Invalid("embedded oMLX package pins are invalid"))?;
        if !pins.wheels.iter().any(|pin| {
            pin.name == "omlx" && pin.version == super::super::OMLX_VERSION && !pin.build_only
        }) || !pins.python.version.starts_with("3.13.")
        {
            return Err(ProvisionError::Invalid(
                "embedded Python or oMLX version differs from the compatibility patch",
            ));
        }
        Ok(pins)
    }

    pub fn identity() -> String {
        let mut digest = Sha256::new();
        digest.update(b"quip-managed-omlx-environment-v1\0");
        digest.update(MAC_PINS.as_bytes());
        digest.update(COMPAT.as_bytes());
        digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub fn manifest(&self, identity: &str) -> Result<ArtifactManifest, ProvisionError> {
        let files = [&self.uv, &self.python]
            .into_iter()
            .chain(&self.wheels)
            .chain(&self.sources)
            .map(|pin| Artifact::new(&pin.path, &pin.url, pin.size, &pin.sha256))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ArtifactManifest::new(identity, files)?)
    }

    pub fn engine_distributions(&self) -> impl Iterator<Item = &Pin> {
        self.wheels
            .iter()
            .filter(|pin| !pin.build_only)
            .chain(&self.sources)
    }
}
