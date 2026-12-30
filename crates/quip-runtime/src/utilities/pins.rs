//! Official GitHub release assets. Check both GitHub's asset digests and
//! the projects' published checksums when updating. For ripgrep, pin the
//! exact archive member and its extracted bytes independently.

use quip_models::download::{Artifact, DownloadError};

#[derive(Clone, Copy)]
pub(super) struct Tool {
    pub name: &'static str,
    pub url: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
    pub archive: Option<Archive>,
    pub notice: &'static [u8],
}

#[derive(Clone, Copy)]
pub(super) struct Archive {
    pub member: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

impl Tool {
    pub fn artifact(self) -> Result<Artifact, DownloadError> {
        let (size, hash) = match self.archive {
            Some(archive) => (archive.bytes, archive.sha256),
            None => (self.bytes, self.sha256),
        };
        Artifact::new(self.name, self.url, size, hash)
    }
}

pub(super) fn host() -> Option<&'static [Tool; 2]> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some(&LINUX)
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some(&MACOS)
    } else {
        None
    }
}

pub(super) const LINUX: [Tool; 2] = [
    Tool {
        name: "rg",
        notice: include_bytes!("ripgrep.NOTICE"),
        url: "https://github.com/BurntSushi/ripgrep/releases/download/16.0.0/ripgrep-16.0.0-x86_64-unknown-linux-musl.tar.gz",
        bytes: 5_220_648,
        sha256: "a60f4ad2206cb0234c077d9789231fd8a0f9895ff2e2dbbb3d2c944dc14b2613",
        archive: Some(Archive {
            member: "ripgrep-16.0.0-x86_64-unknown-linux-musl/rg",
            bytes: 2_230_229,
            sha256: "54268ab4643c00a290a29b0086066d64b3f56236dd805ec64629a86f9bd29fd0",
        }),
    },
    Tool {
        name: "jq",
        notice: include_bytes!("jq.NOTICE"),
        url: "https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-linux-amd64",
        bytes: 2_267_912,
        sha256: "b1c22172dd303f3be49e935aa56aa48a8b7a46e0bc838b4997d3bb451495870f",
        archive: None,
    },
];

pub(super) const MACOS: [Tool; 2] = [
    Tool {
        name: "rg",
        notice: include_bytes!("ripgrep.NOTICE"),
        url: "https://github.com/BurntSushi/ripgrep/releases/download/16.0.0/ripgrep-16.0.0-aarch64-apple-darwin.tar.gz",
        bytes: 3_833_536,
        sha256: "de3a7aa933fb5f2ddfcbf6043b4276fe59d0df08bc91d9003e64050e834e4b24",
        archive: Some(Archive {
            member: "ripgrep-16.0.0-aarch64-apple-darwin/rg",
            bytes: 1_750_703,
            sha256: "5a145656d5067144001bfce6648767fd3254599aa736f1ffdb7fb907760b8ca1",
        }),
    },
    Tool {
        name: "jq",
        notice: include_bytes!("jq.NOTICE"),
        url: "https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-macos-arm64",
        bytes: 841_504,
        sha256: "2d75340ba57a4b4b4c8708a21c2dc8e958a48aaa8bba13b27f77f6e4c0eca07e",
        archive: None,
    },
];
