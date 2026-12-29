//! Model inventory, verification and completions in a throwaway home
//! without a daemon or a download.

use serde_json::Value;
use std::{os::unix::fs::PermissionsExt, path::Path, process::Command};

const SUPPORTED: bool = cfg!(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64")
));

/// `quip ARGS` with `home` as HOME and no directory or earlier install
/// named by the environment.
fn quip(home: &Path, args: &[&str]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
    command
        .args(args)
        .env("HOME", home)
        .env_remove(quip_runtime::migration::CONFIG_VAR);
    for name in [
        "QUIP_HOME",
        "QUIP_CONFIG_HOME",
        "STRAPON_HOME",
        "STRAPON_CONFIG_HOME",
    ]
    .into_iter()
    .chain(quip_runtime::migration::RUNTIME_VARS)
    {
        command.env_remove(name);
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn private_home() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    root
}

#[test]
fn both_model_spellings_show_the_inventory_and_verify_an_empty_home_offline() {
    let root = private_home();
    let home = root.path();
    let available: Value =
        serde_json::from_str(&quip(home, &["model", "available", "--json"])).unwrap();
    for name in ["model", "models"] {
        let shown = quip(home, &[name]);
        let inventory: Value = serde_json::from_str(&quip(home, &[name, "--json"])).unwrap();
        assert_eq!(inventory["installed"], serde_json::json!([]));
        assert_eq!(inventory["available"], available["models"]);
        if SUPPORTED {
            let (installed, downloads) = shown.split_once("Available to download\n").unwrap();
            assert!(installed.starts_with("Installed models\n"), "{shown}");
            assert!(installed.contains("No installed models"), "{shown}");
            for entry in quip_models::catalog::MODEL_CATALOG {
                let command = format!("quip model download {}", entry.id);
                assert!(
                    downloads.lines().any(|line| line.ends_with(&command)),
                    "{shown}"
                );
            }
        }
        let verified = quip(home, &[name, "verify"]);
        assert!(verified.contains("No local models to verify"), "{verified}");
        assert!(!home.join(".quip").exists());
    }
}

#[test]
fn explicit_completions_print_shell_scripts_without_installing_them() {
    let root = private_home();
    for (shell, registration) in [
        ("bash", "complete -o"),
        ("zsh", "compdef _quip_models quip"),
        ("fish", "complete -c quip"),
    ] {
        let script = quip(root.path(), &["completions", shell]);
        assert!(script.contains(registration), "{shell}: {script}");
        assert!(script.contains("download") && script.contains("verify"));
        assert!(!script.contains("@models@"));
        for entry in quip_models::catalog::MODEL_CATALOG {
            assert!(script.contains(entry.id), "{shell}: {}", entry.id);
        }
        assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
    }
}

#[test]
fn a_fresh_home_lists_no_installed_models_and_the_downloads_it_offers() {
    let root = private_home();
    let home = root.path();

    let listed: Value = serde_json::from_str(&quip(home, &["model", "list", "--json"])).unwrap();
    assert_eq!(listed["models"], serde_json::json!([]));
    let available: Value =
        serde_json::from_str(&quip(home, &["model", "available", "--json"])).unwrap();
    let field = |name: &str| -> Vec<String> {
        available["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model[name].as_str().unwrap().to_owned())
            .collect()
    };
    if SUPPORTED {
        let expected = [
            "qwen4-abliterated",
            "qwen4-standard",
            "nemotron-cascade-3",
            "muse-glimmer-1-5-standard",
            "muse-glimmer-1-5-abliterated",
            "muse-glimmer-1-5-qad-abliterated",
            "mistral-5-nano-standard",
            "mistral-5-nano-abliterated",
            "mistral-5-nano-heretic",
            "mistral-5-nano-kitani",
        ];
        assert_eq!(field("id"), expected);
        assert_eq!(field("state"), vec!["not_downloaded"; expected.len()]);
        // The default config directory needs no `--config-dir`.
        assert_eq!(
            field("command"),
            expected.map(|id| format!("quip model download {id}"))
        );
        assert!(quip(home, &["model", "list"]).starts_with("No curated models are installed."));
        let shown = quip(home, &["model", "available"]);
        assert!(shown.starts_with("id "), "{shown}");
        assert!(
            shown.contains("quip model download qwen4-standard\n"),
            "{shown}"
        );
    } else {
        assert!(field("id").is_empty());
    }
    // Listing writes nothing, not even the config directory.
    assert!(!home.join(".quip").exists());
}

/// Another config directory is named in the commands, and one Quip cannot
/// use leaves every model's state unknown, which `list` shows rather than
/// saying none is installed.
#[test]
fn another_config_directory_is_named_and_an_unusable_one_is_a_state() {
    let root = private_home();
    let home = root.path();
    let config = home.join("other config");
    std::fs::create_dir(&config).unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config_dir = config.to_str().unwrap();
    let shown = quip(home, &["--config-dir", config_dir, "model", "list"]);
    let available: Value = serde_json::from_str(&quip(
        home,
        &["--config-dir", config_dir, "model", "available", "--json"],
    ))
    .unwrap();
    if !SUPPORTED {
        return;
    }
    assert!(!shown.contains("No curated models"), "{shown}");
    assert!(
        shown.contains("could not check: the config directory is not private"),
        "{shown}"
    );
    assert!(shown.contains("`quip doctor --config-dir '"), "{shown}");
    let listed: Value = serde_json::from_str(&quip(
        home,
        &["--config-dir", config_dir, "model", "list", "--json"],
    ))
    .unwrap();
    assert_eq!(listed["models"][0]["verification"], "unknown");
    assert_eq!(
        listed["models"][0]["reason"],
        "the config directory is not private"
    );
    let command = available["models"][1]["command"].as_str().unwrap();
    assert!(
        command.starts_with("quip model download qwen4-standard --config-dir '")
            && command.ends_with("other config'"),
        "{command}"
    );
    assert_eq!(available["models"][1]["present_bytes"], Value::Null);
}
