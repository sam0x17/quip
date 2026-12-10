use quip_runtime::{Settings, SettingsStore};
use std::{
    io::Write,
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Command, Output, Stdio},
};

fn cli(root: &Path, arguments: &[&str], input: Option<&str>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_quip"))
        .env_remove("HOME")
        .env("EDITOR", "/an/editor/that/must/not/be/executed")
        .arg("--state-dir")
        .arg(root.join("state"))
        .arg("--config-dir")
        .arg(root.join("config"))
        .arg("settings")
        .args(arguments)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(input) = input
        && let Err(error) = child.stdin.take().unwrap().write_all(input.as_bytes())
    {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }
    child.wait_with_output().unwrap()
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn init_show_and_long_prompt_update_preserve_private_state_and_cas() {
    let root = tempfile::tempdir().unwrap();
    let initial = cli(root.path(), &["init"], None);
    success(&initial);
    assert!(!root.path().join("state").exists());
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    let first = store.load().unwrap();
    assert_eq!(
        std::fs::metadata(root.path().join("config/settings.toml"))
            .unwrap()
            .mode()
            & 0o777,
        0o600
    );

    let shown = cli(root.path(), &["show"], None);
    success(&shown);
    assert_eq!(shown.stdout, first.toml.as_bytes());
    let json = cli(root.path(), &["show", "--json"], None);
    success(&json);
    let metadata: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(metadata["desired_stamp"]["digest"], first.stamp.digest);
    assert_eq!(metadata["apply_mode"], "on_daemon_start");
    assert!(metadata["applied_record"].is_null());

    let prompt = format!("{}\nPreserve Unicode: café λ.\n", "a".repeat(60_000));
    let revision = first.stamp.revision.to_string();
    let updated = cli(
        root.path(),
        &[
            "update",
            "--system-prompt-stdin",
            "--expected-revision",
            &revision,
            "--expected-digest",
            &first.stamp.digest,
        ],
        Some(&prompt),
    );
    success(&updated);
    let second = store.load().unwrap();
    assert_eq!(second.settings.system_prompt, prompt);
    assert_eq!(second.stamp.revision, first.stamp.revision + 1);
    assert_ne!(second.stamp.digest, first.stamp.digest);
    let mut receipt: serde_json::Value = serde_json::from_slice(&updated.stdout).unwrap();
    assert_eq!(receipt["activation"], "next_daemon_start");
    assert!(
        receipt
            .as_object_mut()
            .unwrap()
            .remove("system_prompt")
            .is_none()
    );

    let stale = cli(
        root.path(),
        &[
            "update",
            "--system-prompt-stdin",
            "--expected-revision",
            &revision,
            "--expected-digest",
            &first.stamp.digest,
        ],
        Some("stale overwrite"),
    );
    assert!(!stale.status.success());
    assert_eq!(store.load().unwrap().toml, second.toml);
    assert!(!cli(root.path(), &["init"], None).status.success());
    assert_eq!(store.load().unwrap().toml, second.toml);
}

#[test]
fn document_updates_keep_comments_and_invalid_input_leaves_original_unchanged() {
    let root = tempfile::tempdir().unwrap();
    success(&cli(root.path(), &["init"], None));
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    let first = store.load().unwrap();
    let edited = format!("# retain this user comment\n{}", first.toml);
    success(&cli(root.path(), &["edit", "--stdin"], Some(&edited)));
    success(&cli(
        root.path(),
        &["update", "--system-prompt-stdin"],
        Some("new instructions"),
    ));
    let current = store.load().unwrap();
    assert!(current.toml.contains("# retain this user comment"));
    assert_eq!(current.settings.system_prompt, "new instructions");

    for invalid in [
        "[broken",
        "private_unknown_field = 'do-not-print-this-value'\n",
    ] {
        let output = cli(root.path(), &["update", "--stdin"], Some(invalid));
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("do-not-print-this-value"));
        assert_eq!(store.load().unwrap().toml, current.toml);
    }
    let oversized = "x".repeat(quip_runtime::MAX_SYSTEM_PROMPT_BYTES + 1);
    assert!(
        !cli(
            root.path(),
            &["update", "--system-prompt-stdin"],
            Some(&oversized)
        )
        .status
        .success()
    );
    assert_eq!(store.load().unwrap().toml, current.toml);
}

#[test]
fn redirected_edit_does_not_launch_an_editor_or_change_settings() {
    let root = tempfile::tempdir().unwrap();
    success(&cli(root.path(), &["init"], None));
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    let before = store.load().unwrap().toml;
    let output = cli(root.path(), &["edit"], None);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--stdin"));
    assert_eq!(store.load().unwrap().toml, before);
}

#[test]
fn init_and_update_accept_document_files_without_consuming_stdin() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("settings source with spaces.toml");
    let mut initial = Settings {
        system_prompt: "from a file".into(),
        ..Settings::default()
    };
    std::fs::write(&path, initial.to_toml().unwrap()).unwrap();
    success(&cli(
        root.path(),
        &["init", "--file", path.to_str().unwrap()],
        None,
    ));
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    assert_eq!(store.load().unwrap().settings.system_prompt, "from a file");
    initial.system_prompt = "updated file".into();
    std::fs::write(&path, initial.to_toml().unwrap()).unwrap();
    success(&cli(
        root.path(),
        &["update", "--file", path.to_str().unwrap()],
        None,
    ));
    assert_eq!(store.load().unwrap().settings.system_prompt, "updated file");
}

#[test]
fn stdin_documents_carry_preference_tables_up_to_eight_mebibytes() {
    let root = tempfile::tempdir().unwrap();
    let document = "schema_version = 1\nrevision = 0\n\n[execution]\nmode = \"journal_only\"\n\n\
        # Interface preferences.\n[ui]\ntui_mode = \"regular\"\nquiet_startup = \"header\"\n\n\
        [thinking.models]\n\"qwen3.5\" = \"medium\"\n";
    success(&cli(root.path(), &["init", "--stdin"], Some(document)));
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    let initial = store.load().unwrap();
    assert_eq!(initial.settings.ui.tui_mode, quip_types::TuiMode::Regular);
    // A document update keeps the exact text, comments included.
    success(&cli(root.path(), &["update", "--stdin"], Some(document)));
    let updated = store.load().unwrap();
    assert_eq!(
        updated.toml,
        document.replace("revision = 0", "revision = 1")
    );
    assert_eq!(
        updated.settings.thinking.models["qwen3.5"],
        "medium".to_owned()
    );

    let padding = quip_runtime::MAX_SETTINGS_BYTES - document.len() - "#\n".len();
    let largest = format!("{document}#{}\n", "x".repeat(padding));
    success(&cli(root.path(), &["update", "--stdin"], Some(&largest)));
    let stored = store.load().unwrap();
    assert_eq!(stored.toml.len(), quip_runtime::MAX_SETTINGS_BYTES);
    assert!(stored.toml.contains("# Interface preferences."));

    let output = cli(
        root.path(),
        &["update", "--stdin"],
        Some(&format!("{largest}#")),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("8388608-byte limit"));
    assert_eq!(store.load().unwrap().toml, stored.toml);
}
