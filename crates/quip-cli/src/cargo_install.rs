//! Cargo's install tracker, `<root>/.crates2.json`. Both updaters find the
//! package that installed `quip` there and rebuild it with the flags Cargo
//! recorded for it.

use semver::Version;
use serde::Deserialize;
use std::{collections::BTreeMap, fs::File, io, path::Path};

/// The package that provides the `quip` binary.
pub(crate) const PACKAGE: &str = "quip-cli";

#[derive(Deserialize)]
struct Tracker {
    installs: BTreeMap<String, CargoInstall>,
}

/// One install record. Cargo writes more fields; only these matter here.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct CargoInstall {
    pub(crate) bins: Vec<String>,
    pub(crate) version_req: Option<String>,
    #[serde(default)]
    pub(crate) features: Vec<String>,
    #[serde(default)]
    pub(crate) all_features: bool,
    #[serde(default)]
    pub(crate) no_default_features: bool,
    pub(crate) profile: Option<String>,
    pub(crate) target: Option<String>,
}

impl CargoInstall {
    /// The recorded build flags, in the order both updaters pass them.
    pub(crate) fn flags(&self) -> Vec<String> {
        let mut flags = Vec::new();
        if let Some(profile) = &self.profile {
            flags.extend(["--profile".into(), profile.clone()]);
        }
        if let Some(target) = &self.target {
            flags.extend(["--target".into(), target.clone()]);
        }
        if self.all_features {
            flags.push("--all-features".into());
        }
        if self.no_default_features {
            flags.push("--no-default-features".into());
        }
        if !self.features.is_empty() {
            flags.extend(["--features".into(), self.features.join(",")]);
        }
        flags
    }
}

/// The package that installed `quip` under a Cargo root, split from its
/// package ID, such as `quip-cli 0.1.0 (sparse+https://index.crates.io/)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Tracked {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) source: String,
    pub(crate) install: CargoInstall,
}

impl Tracked {
    /// Whether this records `quip-cli` at `version` from crates.io.
    pub(crate) fn is_crates_io_release(&self, version: &Version) -> bool {
        self.name == PACKAGE
            && Origin::of(&self.source) == Origin::CratesIo
            && Version::parse(&self.version).is_ok_and(|tracked| tracked == *version)
    }
}

/// Where a package came from, read from the source in its package ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    CratesIo,
    Git,
    Path,
    Other,
}

impl Origin {
    pub(crate) fn of(source: &str) -> Self {
        match source {
            "registry+https://github.com/rust-lang/crates.io-index"
            | "sparse+https://index.crates.io/" => Self::CratesIo,
            source if source.starts_with("git+") => Self::Git,
            source if source.starts_with("path+") => Self::Path,
            _ => Self::Other,
        }
    }
}

/// The Cargo root of a launcher at `<root>/bin/quip`.
pub(crate) fn root_of(launcher: &Path) -> Option<&Path> {
    launcher
        .ends_with("bin/quip")
        .then(|| launcher.parent()?.parent())
        .flatten()
}

/// `None` without a tracker, or unless exactly one package installed `quip`.
/// A tracker that is not valid JSON is an error.
pub(crate) fn quip_owner(root: &Path) -> io::Result<Option<Tracked>> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    // A daemon can inspect the tracker after an update. Never wait for
    // a FIFO writer or let a growing file keep the worker alive.
    const LIMIT: u64 = 16 * 1024 * 1024;
    let file = match File::options()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(root.join(".crates2.json"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid Cargo install tracker",
        ));
    }
    let mut data = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Cargo install tracker too large",
        ));
    }
    let tracker: Tracker = serde_json::from_slice(&data)?;
    let mut owners = tracker
        .installs
        .into_iter()
        .filter(|(_, install)| install.bins.iter().any(|name| name == "quip"));
    let Some((id, install)) = owners.next() else {
        return Ok(None);
    };
    if owners.next().is_some() {
        return Ok(None);
    }
    let parsed = id.split_once(' ').and_then(|(name, rest)| {
        let (version, source) = rest.split_once(" (")?;
        Some((name, version, source.strip_suffix(')')?))
    });
    Ok(parsed.map(|(name, version, source)| Tracked {
        name: name.to_owned(),
        version: version.to_owned(),
        source: source.to_owned(),
        install,
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;

    /// Write a tracker with these package IDs, each owning `bins`.
    pub(crate) fn write_tracker(root: &Path, packages: &[(&str, serde_json::Value)]) {
        let installs: serde_json::Map<String, serde_json::Value> = packages
            .iter()
            .map(|(id, record)| ((*id).to_owned(), record.clone()))
            .collect();
        fs::write(
            root.join(".crates2.json"),
            serde_json::to_vec(&serde_json::json!({ "installs": installs })).unwrap(),
        )
        .unwrap();
    }

    fn quip() -> serde_json::Value {
        serde_json::json!({ "bins": ["quip"], "profile": "release" })
    }

    #[test]
    fn classifies_each_install_source() {
        for (source, origin) in [
            (
                "registry+https://github.com/rust-lang/crates.io-index",
                Origin::CratesIo,
            ),
            ("sparse+https://index.crates.io/", Origin::CratesIo),
            ("git+https://github.com/sam0x17/quip#0123", Origin::Git),
            (
                "git+https://github.com/sam0x17/quip?branch=main#0123",
                Origin::Git,
            ),
            (
                "git+https://github.com/sam0x17/quip?rev=0123#0123",
                Origin::Git,
            ),
            (
                "git+https://github.com/sam0x17/quip?tag=v1#0123",
                Origin::Git,
            ),
            ("path+file:///home/user/quip/crates/quip-cli", Origin::Path),
            ("registry+file:///srv/registry/index", Origin::Other),
            ("sparse+https://registry.example.com/index/", Origin::Other),
            ("sparse+https://index.crates.io", Origin::Other),
        ] {
            let temp = tempfile::tempdir().unwrap();
            write_tracker(
                temp.path(),
                &[(&format!("quip-cli 0.1.0 ({source})"), quip())],
            );
            let tracked = quip_owner(temp.path()).unwrap().unwrap();
            assert_eq!(
                (tracked.name.as_str(), tracked.version.as_str()),
                (PACKAGE, "0.1.0")
            );
            assert_eq!(tracked.source, source);
            assert_eq!(Origin::of(&tracked.source), origin, "{source}");
        }
    }

    #[test]
    fn finds_the_root_of_a_bin_quip_launcher() {
        assert_eq!(
            root_of(Path::new("/home/user/.cargo/bin/quip")),
            Some(Path::new("/home/user/.cargo"))
        );
        assert_eq!(root_of(Path::new("/bin/quip")), Some(Path::new("/")));
        for other in [
            "/home/user/.cargo/bin/quip-dev",
            "/home/user/.cargo/quip",
            "/config/service/bin/0123/quip",
            "quip",
        ] {
            assert_eq!(root_of(Path::new(other)), None, "{other}");
        }
    }

    #[test]
    fn a_crates_io_release_matches_name_source_and_version() {
        let tracked = |id: &str| {
            let temp = tempfile::tempdir().unwrap();
            write_tracker(temp.path(), &[(id, quip())]);
            quip_owner(temp.path()).unwrap().unwrap()
        };
        let version = Version::parse("0.1.2").unwrap();
        for source in [
            "sparse+https://index.crates.io/",
            "registry+https://github.com/rust-lang/crates.io-index",
        ] {
            let id = format!("quip-cli 0.1.2 ({source})");
            assert!(tracked(&id).is_crates_io_release(&version), "{id}");
        }
        for id in [
            "quip-cli 0.1.1 (sparse+https://index.crates.io/)",
            "quip-cli 0.1.2+local (sparse+https://index.crates.io/)",
            "quip-cli 0.1.2 (git+https://github.com/sam0x17/quip#0123)",
            "quip-cli 0.1.2 (path+file:///home/user/quip/crates/quip-cli)",
            "quip 0.1.2 (sparse+https://index.crates.io/)",
            "quip-cli latest (sparse+https://index.crates.io/)",
        ] {
            assert!(!tracked(id).is_crates_io_release(&version), "{id}");
        }
    }

    #[test]
    fn finds_no_owner_unless_exactly_one_package_installed_quip() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(quip_owner(temp.path()).unwrap(), None);
        fs::write(temp.path().join(".crates2.json"), "{not json").unwrap();
        assert!(quip_owner(temp.path()).is_err());
        let crates_io = "quip-cli 0.1.0 (sparse+https://index.crates.io/)";
        let other = serde_json::json!({ "bins": ["rg"] });
        write_tracker(
            temp.path(),
            &[(
                "ripgrep 14.1.1 (sparse+https://index.crates.io/)",
                other.clone(),
            )],
        );
        assert_eq!(quip_owner(temp.path()).unwrap(), None);
        write_tracker(
            temp.path(),
            &[
                (crates_io, quip()),
                ("quip 2.0.0 (sparse+https://index.crates.io/)", quip()),
            ],
        );
        assert_eq!(quip_owner(temp.path()).unwrap(), None);
        write_tracker(
            temp.path(),
            &[("quip 2.0.0 (sparse+https://index.crates.io/)", quip())],
        );
        let foreign = quip_owner(temp.path()).unwrap().unwrap();
        assert_eq!(
            (foreign.name.as_str(), foreign.version.as_str()),
            ("quip", "2.0.0")
        );
        write_tracker(temp.path(), &[(crates_io, quip()), ("rg", other)]);
        assert_eq!(quip_owner(temp.path()).unwrap().unwrap().name, PACKAGE);
        write_tracker(temp.path(), &[("quip-cli 0.1.0", quip())]);
        assert_eq!(quip_owner(temp.path()).unwrap(), None);
    }

    #[test]
    fn rebuilds_with_the_recorded_flags_in_a_fixed_order() {
        let install =
            |record: serde_json::Value| -> CargoInstall { serde_json::from_value(record).unwrap() };
        assert!(
            install(serde_json::json!({ "bins": ["quip"] }))
                .flags()
                .is_empty()
        );
        assert_eq!(
            install(serde_json::json!({
                "bins": ["quip"],
                "features": ["a", "b"],
                "all_features": true,
                "no_default_features": true,
                "profile": "release",
                "target": "x86_64-unknown-linux-gnu",
                "rustc": "rustc 1.92.0",
                "version_req": "=0.1.0",
            }))
            .flags(),
            [
                "--profile",
                "release",
                "--target",
                "x86_64-unknown-linux-gnu",
                "--all-features",
                "--no-default-features",
                "--features",
                "a,b",
            ]
        );
    }
}
