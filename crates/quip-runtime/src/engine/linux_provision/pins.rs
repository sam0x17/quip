use super::{Build, ProvisionError};
use quip_models::download::{Artifact, ArtifactManifest};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::Path};

const CATALOG: &str = include_str!("linux-amd64.json");
// Upstream Ubuntu CUDA 12.8 release. The release tarball includes the
// license and uses the same CUDA runtime as the original server. The
// release workflow builds without NCCL.
const RELEASE: &str = include_str!("linux-amd64-b13805.json");
const RELEASE_URL: &str = "https://github.com/ggml-org/llama.cpp/releases/download/b13805/";
const REGISTRY: &str = "https://ghcr.io/v2/ggml-org/llama.cpp/blobs/sha256:";

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Format {
    Oci,
    Release,
    Deb,
    File,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pins {
    source: String,
    oci_manifest: Option<String>,
    pub packages: Vec<Package>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Package {
    pub kind: Format,
    pub cache_name: String,
    pub bytes: u64,
    pub sha256: String,
    url: String,
    pub members: Vec<Member>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Member {
    pub member: String,
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
}

impl Pins {
    pub fn load(build: Build) -> Result<Self, ProvisionError> {
        let base: Self = serde_json::from_str(CATALOG)?;
        let pins = match build {
            Build::B13085 => base,
            Build::B13805 => {
                let mut release: Self = serde_json::from_str(RELEASE)?;
                if !matches!(release.packages.as_slice(), [pkg] if pkg.kind == Format::Release
                    && pkg.url.strip_prefix(RELEASE_URL) == Some(&pkg.cache_name))
                {
                    return Err(ProvisionError::Invalid("invalid CUDA release asset pin"));
                }
                release.packages.extend(
                    base.packages
                        .into_iter()
                        .filter(|pkg| pkg.kind == Format::Deb && pkg.cache_name != "libnccl2.deb"),
                );
                release
            }
        };
        if pins.source != build.revision()
            || (build == Build::B13085
                && !pins
                    .oci_manifest
                    .as_deref()
                    .is_some_and(|id| id.starts_with("sha256:")))
        {
            return Err(ProvisionError::Invalid("invalid CUDA server revision pin"));
        }
        let mut names = BTreeSet::new();
        for package in &pins.packages {
            if package.kind == Format::Oci
                && package.url.strip_prefix(REGISTRY) != Some(&package.sha256)
            {
                return Err(ProvisionError::Invalid("invalid CUDA server layer pin"));
            }
            for member in &package.members {
                if member.name.is_empty()
                    || !member
                        .name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
                    || Path::new(&member.name).file_name().is_none()
                    || !names.insert(&member.name)
                {
                    return Err(ProvisionError::Invalid(
                        "invalid CUDA installation filename",
                    ));
                }
            }
        }
        Ok(pins)
    }

    pub fn identity(build: Build) -> String {
        let mut digest = Sha256::new();
        digest.update(CATALOG);
        if build == Build::B13805 {
            digest.update(RELEASE);
        }
        hex(&digest.finalize())
    }

    pub fn manifest(
        &self,
        identity: &str,
        token: Option<&str>,
    ) -> Result<ArtifactManifest, ProvisionError> {
        let mut artifacts = Vec::with_capacity(self.packages.len());
        for pkg in &self.packages {
            let mut artifact = Artifact::new(&pkg.cache_name, &pkg.url, pkg.bytes, &pkg.sha256)?;
            if let Some(token) = token.filter(|_| pkg.kind == Format::Oci) {
                artifact = artifact.with_bearer_token(token)?;
            }
            artifacts.push(artifact);
        }
        Ok(ArtifactManifest::new(identity, artifacts)?)
    }

    /// A digest of the names and hashes of every file the packages of one
    /// kind install, so it changes only when those files change.
    pub fn component_identity(&self, kind: Format) -> String {
        let mut hash = Sha256::new();
        hash.update(b"quip-llama-components-v1\0");
        for member in self
            .packages
            .iter()
            .filter(|pkg| pkg.kind == kind)
            .flat_map(|pkg| &pkg.members)
        {
            for part in [&member.name, &member.sha256] {
                hash.update(part.as_bytes());
                hash.update([0]);
            }
        }
        hex(&hash.finalize())
    }

    pub fn members(&self) -> impl Iterator<Item = &Member> {
        self.packages.iter().flat_map(|pkg| &pkg.members)
    }
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
