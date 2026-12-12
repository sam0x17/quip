//! `quip model list` and `quip model available` in a throwaway home: what
//! a fresh install has, as text and JSON, without a daemon or a download.

use serde_json::Value;
use std::{os::unix::fs::PermissionsExt, process::Command};

fn quip(config: &std::path::Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_quip"))
        .arg("--config-dir")
        .arg(config)
        .args(args)
        .env_remove("STRAPON_HOME")
        .env_remove("STRAPON_CONFIG_HOME")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn a_fresh_home_lists_no_installed_models_and_the_downloads_it_offers() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let config = root.path().join("config");
    let supported = cfg!(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ));

    let listed: Value = serde_json::from_str(&quip(&config, &["model", "list", "--json"])).unwrap();
    assert_eq!(listed["models"], serde_json::json!([]));
    let available: Value =
        serde_json::from_str(&quip(&config, &["model", "available", "--json"])).unwrap();
    let ids: Vec<_> = available["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["id"].as_str().unwrap().to_owned())
        .collect();
    let commands: Vec<_> = available["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["command"].as_str().unwrap().to_owned())
        .collect();
    if supported {
        assert_eq!(ids, ["qwen4-abliterated", "qwen4-standard"]);
        assert_eq!(
            commands,
            [
                "quip model download qwen4-abliterated",
                "quip model download qwen4-standard"
            ]
        );
        assert!(quip(&config, &["model", "list"]).starts_with("No curated models are installed."));
        let shown = quip(&config, &["model", "available"]);
        assert!(shown.starts_with("id "), "{shown}");
        assert!(
            shown.contains("quip model download qwen4-standard"),
            "{shown}"
        );
    } else {
        assert!(ids.is_empty());
    }
    // Listing writes nothing, not even the config directory.
    assert!(!config.exists());
}
