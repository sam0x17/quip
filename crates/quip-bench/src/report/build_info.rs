//! How the measured `quip` and the harness were built (design 4.12, 4.13).
//!
//! Gated numbers come from `quip-cli` built on its own, so the report records
//! the binary's hash and a digest of the features `cargo tree` resolves for
//! it, beside the checkout's commit, lockfile, compiler and Cargo profile.

use super::{Build, ProfileSettings};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::Path,
    process::{Command, Stdio},
};

/// Lower-case SHA-256 of a file's bytes.
pub fn file_sha256(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn output(command: &mut Command) -> Option<String> {
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

impl Build {
    /// The build facts of the checkout at `checkout` for Cargo profile
    /// `profile` (`release`, or `dev`/`debug`), measuring `quip_bin`. A fact
    /// that cannot be read (no Git, no Cargo) is `None`, which a full run
    /// counts against its qualification.
    pub fn collect(checkout: &Path, profile: &str, quip_bin: Option<&Path>) -> Build {
        let git = |args: &[&str]| output(Command::new("git").arg("-C").arg(checkout).args(args));
        let git_commit = git(&["rev-parse", "HEAD"])
            .map(|commit| commit.trim().to_owned())
            .filter(|commit| commit.len() >= 40);
        let git_dirty = git_commit
            .as_ref()
            .and_then(|_| git(&["status", "--porcelain"]))
            .map(|status| !status.trim().is_empty());
        let rustc_version = output(Command::new("rustc").arg("-vV").current_dir(checkout));
        let rustc = rustc_version
            .as_deref()
            .and_then(|version| version.lines().next())
            .map(str::to_owned);
        let target = rustc_version.as_deref().and_then(|version| {
            version
                .lines()
                .find_map(|line| Some(line.strip_prefix("host: ")?.trim().to_owned()))
        });
        let profile_settings = fs::read_to_string(checkout.join("Cargo.toml"))
            .ok()
            .and_then(|manifest| profile_settings(&manifest, profile));
        let rustflags = rustflags();
        let profile_hash = profile_settings.as_ref().map(|settings| {
            let canonical = json!({
                "profile_settings": settings,
                "rustflags": rustflags,
                "target": target,
                "rustc": rustc,
            });
            format!(
                "sha256:{}",
                hex(&Sha256::digest(canonical.to_string().as_bytes()))
            )
        });
        Build {
            git_commit,
            git_dirty,
            cargo_lock_sha256: file_sha256(&checkout.join("Cargo.lock")).ok(),
            rustc,
            target,
            cargo_profile: Some(canonical_profile(profile).into()),
            profile_settings,
            rustflags,
            profile_hash,
            quip_binary_sha256: quip_bin.and_then(|path| file_sha256(path).ok()),
            quip_features_digest: features_digest(checkout),
            quip_build_identity: None,
            harness_binary_sha256: std::env::current_exe()
                .ok()
                .and_then(|path| file_sha256(&path).ok()),
        }
    }
}

/// `RUSTFLAGS` as Cargo receives them.
fn rustflags() -> String {
    if let Ok(encoded) = std::env::var("CARGO_ENCODED_RUSTFLAGS") {
        return encoded.split('\x1f').collect::<Vec<_>>().join(" ");
    }
    std::env::var("RUSTFLAGS").unwrap_or_default()
}

/// `sha256:` over `cargo tree -p quip-cli -e features --locked`, with the
/// checkout's own path taken out so every checkout of a commit agrees.
pub fn features_digest(checkout: &Path) -> Option<String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let tree = output(
        Command::new(cargo)
            .args([
                "tree",
                "-p",
                "quip-cli",
                "-e",
                "features",
                "--locked",
                "--offline",
            ])
            .current_dir(checkout),
    )?;
    let mut tree = tree;
    for spelling in [Some(checkout.to_path_buf()), checkout.canonicalize().ok()]
        .into_iter()
        .flatten()
    {
        tree = tree.replace(spelling.to_string_lossy().as_ref(), "<checkout>");
    }
    Some(format!("sha256:{}", hex(&Sha256::digest(tree.as_bytes()))))
}

fn canonical_profile(profile: &str) -> &str {
    if profile == "debug" { "dev" } else { profile }
}

/// The code-generation settings of Cargo profile `profile` in a workspace
/// manifest: the built-in `dev` or `release` defaults, overridden by the
/// manifest's `[profile.<name>]` tables along their `inherits` chain.
pub fn profile_settings(manifest: &str, profile: &str) -> Option<ProfileSettings> {
    let mut chain = Vec::new();
    let mut name = canonical_profile(profile).to_owned();
    loop {
        if chain.len() > 8 {
            return None;
        }
        let table = profile_table(manifest, &name);
        let parent = match name.as_str() {
            "dev" | "release" => None,
            "test" => Some("dev".to_owned()),
            "bench" => Some("release".to_owned()),
            _ => Some(table.get("inherits")?.as_str()?.to_owned()),
        };
        let builtin = matches!(name.as_str(), "dev" | "release");
        chain.push((name.clone(), table));
        match parent {
            Some(parent) if !builtin => name = parent,
            _ => break,
        }
    }
    let base = chain.last()?.0.clone();
    let mut settings: BTreeMap<String, Value> = if base == "dev" {
        [
            ("opt-level", json!(0)),
            ("debug", json!(true)),
            ("lto", json!(false)),
            ("codegen-units", json!(256)),
        ]
    } else {
        [
            ("opt-level", json!(3)),
            ("debug", json!(false)),
            ("lto", json!(false)),
            ("codegen-units", json!(16)),
        ]
    }
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect();
    for (_, table) in chain.iter().rev() {
        for (key, value) in table {
            settings.insert(key.clone(), value.clone());
        }
    }
    let debug = settings.get("debug").cloned().unwrap_or(Value::Null);
    let no_debuginfo = matches!(&debug, Value::Bool(false))
        || debug.as_u64() == Some(0)
        || debug.as_str() == Some("none");
    // Since Cargo 1.77 a profile without debug information strips it.
    let strip = settings.get("strip").cloned().unwrap_or_else(|| {
        if no_debuginfo {
            json!("debuginfo")
        } else {
            json!("none")
        }
    });
    Some(ProfileSettings {
        lto: settings.get("lto").cloned().unwrap_or(Value::Null),
        codegen_units: settings
            .get("codegen-units")
            .cloned()
            .unwrap_or(Value::Null),
        strip,
        opt_level: settings.get("opt-level").cloned().unwrap_or(Value::Null),
        debug,
    })
}

/// The `key = value` lines of `[profile.<name>]`: strings, integers and
/// booleans, which is all a profile's code-generation keys take.
fn profile_table(manifest: &str, name: &str) -> BTreeMap<String, Value> {
    let header = format!("[profile.{name}]");
    let mut table = BTreeMap::new();
    let mut inside = false;
    for line in manifest.lines() {
        let line = strip_comment(line).trim();
        if line.starts_with('[') {
            inside = line.replace(' ', "") == header;
            continue;
        }
        if !inside {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().trim_matches('"');
        let value = value.trim();
        let value = if let Some(text) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
            json!(text)
        } else if let Ok(number) = value.parse::<u64>() {
            json!(number)
        } else if let Ok(flag) = value.parse::<bool>() {
            json!(flag)
        } else {
            continue;
        };
        table.insert(key.to_owned(), value);
    }
    table
}

/// The line without a `#` comment outside quotes.
fn strip_comment(line: &str) -> &str {
    let mut quoted = false;
    for (index, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '#' if !quoted => return &line[..index],
            _ => {}
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"
[workspace]
members = ["crates/*"]

[profile.release]
lto = "thin" # comment
codegen-units = 1
strip = true

[profile.profiling]
inherits = "release"
strip = false
debug = "line-tables-only"

[profile.loop-a]
inherits = "loop-b"

[profile.loop-b]
inherits = "loop-a"
"#;

    fn settings(profile: &str) -> Value {
        serde_json::to_value(profile_settings(MANIFEST, profile).unwrap()).unwrap()
    }

    #[test]
    fn profiles_follow_defaults_overrides_and_inheritance() {
        assert_eq!(
            settings("release"),
            json!({"lto": "thin", "codegen-units": 1, "strip": true, "opt-level": 3, "debug": false})
        );
        assert_eq!(
            settings("profiling"),
            json!({"lto": "thin", "codegen-units": 1, "strip": false, "opt-level": 3,
                   "debug": "line-tables-only"})
        );
        let dev = json!({"lto": false, "codegen-units": 256, "strip": "none", "opt-level": 0,
                         "debug": true});
        assert_eq!(settings("dev"), dev);
        assert_eq!(settings("debug"), dev);
        assert_eq!(settings("test"), dev);
        assert_eq!(
            settings("bench"),
            json!({"lto": "thin", "codegen-units": 1, "strip": true, "opt-level": 3,
                   "debug": false})
        );
        // Without an override, a profile with no debug information strips it.
        assert_eq!(
            serde_json::to_value(profile_settings("", "release").unwrap()).unwrap()["strip"],
            json!("debuginfo")
        );
        assert!(profile_settings(MANIFEST, "unknown").is_none());
        assert!(profile_settings(MANIFEST, "loop-a").is_none());
    }

    #[test]
    fn this_checkout_and_binary() {
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let executable = std::env::current_exe().unwrap();
        let build = Build::collect(&checkout, "release", Some(&executable));
        let manifest = fs::read_to_string(checkout.join("Cargo.toml")).unwrap();
        assert_eq!(
            build.profile_settings,
            profile_settings(&manifest, "release")
        );
        assert_eq!(build.cargo_profile.as_deref(), Some("release"));
        assert_eq!(build.cargo_lock_sha256.as_ref().map(String::len), Some(64));
        assert_eq!(
            build.quip_binary_sha256.as_deref(),
            Some(file_sha256(&executable).unwrap().as_str())
        );
        assert_eq!(build.harness_binary_sha256, build.quip_binary_sha256);
        assert!(
            build
                .profile_hash
                .as_deref()
                .is_some_and(|hash| hash.starts_with("sha256:"))
        );
        if checkout.join(".git").exists() {
            assert_eq!(
                build.git_commit.as_ref().map(String::len),
                Some(40),
                "{build:?}"
            );
            assert!(build.git_dirty.is_some());
        }
        assert!(
            build
                .rustc
                .as_deref()
                .is_some_and(|rustc| rustc.starts_with("rustc "))
        );
        assert!(build.target.is_some());
        let digest = build.quip_features_digest.expect("cargo tree runs");
        assert!(digest.starts_with("sha256:"));
        assert_eq!(features_digest(&checkout).as_deref(), Some(digest.as_str()));
    }
}
