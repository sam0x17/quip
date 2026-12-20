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
    assert!(metadata.get("apply_mode").is_none());
    let classes = metadata["apply_classes"].as_array().unwrap();
    for (path, class) in [
        ("system_prompt", "next_turn"),
        ("execution", "next_daemon_start"),
        ("agents", "next_use"),
        ("agents.permissions", "immediate"),
        ("lightpanda", "immediate"),
        ("tools", "immediate"),
        ("default_project_trust", "immediate"),
        ("pirate_face_fallback", "next_use"),
        ("appearance", "client"),
        ("theme_paths", "client"),
        ("context", "next_turn"),
        ("thinking", "next_turn"),
        ("ui", "client"),
        ("images", "next_use"),
        ("images.auto_resize", "unused"),
        ("retry", "next_use"),
        ("steering_mode", "next_use"),
        ("follow_up_mode", "next_use"),
    ] {
        assert!(
            classes.contains(&serde_json::json!({"path": path, "class": class})),
            "{path}"
        );
    }
    // A managed oMLX engine takes a new default model at the next turn.
    assert!(classes.contains(&serde_json::json!({
        "path": "execution.model",
        "class": "next_turn",
        "mode": "managed_omlx",
    })));
    assert!(metadata["applied_record"].is_null());
    assert!(metadata["live"].is_null());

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
    assert_eq!(receipt["activation"], "next_turn");
    assert_eq!(
        receipt["changes"],
        serde_json::json!([{"path": "system_prompt", "class": "next_turn"}])
    );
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

/// Exactly `bytes` bytes of prompt mixing what TOML must escape: quotes,
/// backslashes, a control character, CRLF line ends and multi-byte UTF-8.
fn mixed_prompt(bytes: usize) -> String {
    let unit = "Quote \"names\" and C:\\paths\\ exactly.\u{7}\r\nCafé λ 🙂 stays.\n";
    let mut prompt = unit.repeat(bytes / unit.len());
    prompt.push_str(&"x".repeat(bytes - prompt.len()));
    assert_eq!(prompt.len(), bytes);
    prompt
}

/// The message for a prompt of `bytes` bytes, as the CLI prints it.
fn refused_prompt(bytes: &str) -> String {
    format!("quip: The custom prompt is {bytes} bytes; the limit is {LIMIT_TEXT}.\n")
}

const LIMIT_TEXT: &str = "1,048,576 bytes (1 MiB)";

/// A custom prompt of exactly the limit, mixing what TOML escapes, saves
/// through stdin and reads back byte for byte. One byte more is refused by
/// its size and changes neither the file nor its revision, and so is a
/// prompt longer than a settings document can hold, by the size counted.
#[test]
fn system_prompt_stdin_takes_the_limit_exactly_and_refuses_one_byte_more() {
    use quip_runtime::{MAX_SETTINGS_BYTES, MAX_SYSTEM_PROMPT_BYTES};
    let root = tempfile::tempdir().unwrap();
    success(&cli(root.path(), &["init"], None));
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    let path = root.path().join("config/settings.toml");

    let prompt = mixed_prompt(MAX_SYSTEM_PROMPT_BYTES);
    let saved = cli(
        root.path(),
        &["update", "--system-prompt-stdin"],
        Some(&prompt),
    );
    success(&saved);
    let receipt = receipt(&saved);
    assert_eq!(receipt["activation"], "next_turn");
    assert_eq!(
        receipt["changes"],
        serde_json::json!([{"path": "system_prompt", "class": "next_turn"}])
    );
    let snapshot = store.load().unwrap();
    assert!(snapshot.settings.system_prompt == prompt);
    assert!(snapshot.toml.len() < MAX_SETTINGS_BYTES);
    let shown = cli(root.path(), &["show"], None);
    success(&shown);
    assert!(shown.stdout == snapshot.toml.as_bytes());
    let before = std::fs::read(&path).unwrap();

    let refused = cli(
        root.path(),
        &["update", "--system-prompt-stdin"],
        Some(&format!("{prompt}x")),
    );
    assert!(!refused.status.success());
    let size = quip_runtime::capacity::grouped(MAX_SYSTEM_PROMPT_BYTES as u64 + 1);
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        refused_prompt(&size)
    );
    assert!(std::fs::read(&path).unwrap() == before);
    assert_eq!(store.load().unwrap().stamp, snapshot.stamp);

    let endless = "x".repeat(MAX_SETTINGS_BYTES + 1);
    let refused = cli(
        root.path(),
        &["update", "--system-prompt-stdin"],
        Some(&endless),
    );
    assert!(!refused.status.success());
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        refused_prompt("more than 8,388,608")
    );
    assert!(std::fs::read(&path).unwrap() == before);
}

/// Whole documents carry a custom prompt of exactly the limit through
/// `init --stdin` and `update --stdin`. A document whose prompt is one byte
/// longer is refused by the prompt's size and changes nothing.
#[test]
fn stdin_documents_carry_a_custom_prompt_of_exactly_the_limit() {
    use quip_runtime::MAX_SYSTEM_PROMPT_BYTES;
    let root = tempfile::tempdir().unwrap();
    let document = |prompt: &str| {
        Settings {
            system_prompt: prompt.to_owned(),
            ..Settings::default()
        }
        .to_toml()
        .unwrap()
    };
    let first = mixed_prompt(MAX_SYSTEM_PROMPT_BYTES);
    success(&cli(
        root.path(),
        &["init", "--stdin"],
        Some(&document(&first)),
    ));
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    assert!(store.load().unwrap().settings.system_prompt == first);

    let second: String = first.chars().rev().collect();
    assert_eq!(second.len(), MAX_SYSTEM_PROMPT_BYTES);
    let updated = cli(
        root.path(),
        &["update", "--stdin"],
        Some(&document(&second)),
    );
    success(&updated);
    assert_eq!(receipt(&updated)["activation"], "next_turn");
    let saved = store.load().unwrap();
    assert!(saved.settings.system_prompt == second);
    assert_eq!(saved.stamp.revision, 1);

    let oversized = format!(
        "schema_version = 1\nrevision = 1\nsystem_prompt = \"{}\"\n\n[execution]\nmode = \"journal_only\"\n",
        "x".repeat(MAX_SYSTEM_PROMPT_BYTES + 1)
    );
    for arguments in [&["update", "--stdin"][..], &["init", "--stdin"][..]] {
        let refused = cli(root.path(), arguments, Some(&oversized));
        assert!(!refused.status.success());
        assert_eq!(
            String::from_utf8_lossy(&refused.stderr),
            refused_prompt("1,048,577")
        );
        let unchanged = store.load().unwrap();
        assert_eq!(unchanged.stamp, saved.stamp);
        assert!(unchanged.toml == saved.toml);
    }
    let fresh = tempfile::tempdir().unwrap();
    let refused = cli(fresh.path(), &["init", "--stdin"], Some(&oversized));
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        refused_prompt("1,048,577")
    );
    assert!(!fresh.path().join("config/settings.toml").exists());
}

#[test]
fn a_stdin_document_saves_an_automatic_theme_for_the_terminal() {
    let root = tempfile::tempdir().unwrap();
    success(&cli(root.path(), &["init"], None));
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    let initial = store.load().unwrap();
    let document = format!(
        "{}\n[appearance]\ntheme = \"light/dark\" # follow the terminal\n",
        initial.toml
    );
    let saved = receipt(&cli(root.path(), &["update", "--stdin"], Some(&document)));
    assert_eq!(saved["activation"], "client");
    assert_eq!(
        saved["changes"],
        serde_json::json!([{"path": "appearance.theme", "class": "client"}])
    );
    assert!(
        store
            .load()
            .unwrap()
            .toml
            .contains("theme = \"light/dark\" # follow the terminal")
    );
    let shown = cli(root.path(), &["show", "--json"], None);
    success(&shown);
    let shown: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    // Thinking is hidden by default.
    assert_eq!(
        shown["settings"]["appearance"],
        serde_json::json!({
            "hide_thinking": true,
            "expand_tool_output": false,
            "theme": "light/dark",
        })
    );

    // A theme no file defines still saves; one over the bound does not.
    receipt(&cli(
        root.path(),
        &["set", "appearance.theme", "a/b/c"],
        None,
    ));
    assert_eq!(
        store.load().unwrap().settings.appearance.theme.as_deref(),
        Some("a/b/c")
    );
    let before = store.load().unwrap().toml;
    let long = "x".repeat(quip_types::Appearance::MAX_THEME_BYTES + 1);
    let output = cli(root.path(), &["set", "appearance.theme", &long], None);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("at most 4096 bytes without NUL"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(store.load().unwrap().toml, before);
}

#[test]
fn an_empty_theme_paths_list_written_by_hand_stays_and_reports_no_change() {
    // Such a file still stops a build from before the key, so the rollback
    // notes cannot rely on defaults never being written.
    let root = tempfile::tempdir().unwrap();
    success(&cli(root.path(), &["init"], None));
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    let initial = store.load().unwrap();
    let document = initial
        .toml
        .replace("revision = 0\n", "revision = 0\ntheme_paths = []\n");
    assert_ne!(document, initial.toml);
    let saved = receipt(&cli(root.path(), &["update", "--stdin"], Some(&document)));
    assert_eq!(saved["activation"], "none");
    assert_eq!(saved["changes"], serde_json::json!([]));
    let stored = store.load().unwrap();
    assert!(stored.settings.theme_paths.is_empty());
    assert!(
        stored.toml.contains("\ntheme_paths = []\n"),
        "{}",
        stored.toml
    );
}

/// On managed oMLX a new default model applies at the next turn, so `set`,
/// `update` and `edit` refuse one that is not installed and leave the file
/// as it was, and save an installed one for the next turn.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn a_default_model_that_is_not_installed_is_refused_on_managed_omlx() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let config = root.join("config");
    let store = SettingsStore::open(&config).unwrap();
    let first = store
        .initialize(Settings {
            execution: quip_runtime::ExecutionSettings::ManagedOmlx(
                quip_runtime::ManagedOmlxSettings::new("/fixture/python".into()),
            ),
            ..Settings::default()
        })
        .unwrap();
    let refused = |output: Output, model: &str| {
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("{model} is not installed")),
            "{stderr}"
        );
        assert!(
            stderr.contains(&format!("quip model download {model} --config-dir")),
            "{stderr}"
        );
    };
    refused(
        cli(&root, &["set", "execution.model", "qwen4-standard"], None),
        "qwen4-standard",
    );
    assert_eq!(store.load().unwrap().stamp, first.stamp);

    quip_runtime::engine::omlx::sparse_verified_fixture(
        &config,
        "qwen4-standard",
        &config.join("models").join("qwen4-standard"),
    );
    let saved = receipt(&cli(
        &root,
        &["set", "execution.model", "qwen4-standard"],
        None,
    ));
    assert_eq!(saved["activation"], "next_turn");
    let second = store.load().unwrap();

    // The model it started with is not installed here.
    let back = second.toml.replace("qwen4-standard", "qwen4-abliterated");
    refused(
        cli(&root, &["update", "--stdin"], Some(&back)),
        "qwen4-abliterated",
    );
    refused(
        cli(&root, &["edit", "--stdin"], Some(&back)),
        "qwen4-abliterated",
    );
    assert_eq!(store.load().unwrap().stamp, second.stamp);
}

fn receipt(output: &Output) -> serde_json::Value {
    success(output);
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn local_reasoning_settings_are_validated_per_leaf_and_apply_on_next_use() {
    let root = tempfile::tempdir().unwrap();
    success(&cli(root.path(), &["init"], None));
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    let initial = store.load().unwrap();
    assert!(!initial.toml.contains("[reasoning]"));
    for (path, value) in [
        ("reasoning.budget_percent", "0"),
        ("reasoning.loop_guard", "false"),
        ("reasoning.loop_window_bytes", "32768"),
        ("reasoning.budget_percent", "99"),
        ("reasoning.budget_percent", "1"),
        ("reasoning.loop_window_bytes", "4096"),
    ] {
        let result = receipt(&cli(root.path(), &["set", path, value], None));
        assert_eq!(result["activation"], "next_use");
        assert_eq!(
            result["changes"],
            serde_json::json!([{"path": path, "class": "next_use"}])
        );
    }
    let saved = store.load().unwrap();
    assert_eq!(
        saved.settings.reasoning,
        quip_types::ReasoningSettings {
            budget_percent: 1,
            loop_guard: false,
            loop_window_bytes: 4096,
        }
    );
    for (path, value) in [
        ("reasoning.budget_percent", "100"),
        ("reasoning.loop_window_bytes", "4095"),
        ("reasoning.loop_window_bytes", "32769"),
        ("reasoning.loop_guard", "1"),
        ("reasoning.unknown", "true"),
    ] {
        assert!(
            !cli(root.path(), &["set", path, value], None)
                .status
                .success(),
            "{path}"
        );
        assert_eq!(store.load().unwrap().stamp, saved.stamp);
    }
    for (path, default) in [
        ("reasoning.budget_percent", "75"),
        ("reasoning.loop_window_bytes", "8192"),
        ("reasoning.loop_guard", "true"),
    ] {
        success(&cli(root.path(), &["set", path, default], None));
    }
    let reset = store.load().unwrap();
    assert!(reset.settings.reasoning.is_default());
    assert!(!reset.toml.contains("[reasoning]"));
}

#[test]
fn set_changes_one_leaf_with_a_per_class_receipt_and_keeps_comments() {
    let root = tempfile::tempdir().unwrap();
    let initial = receipt(&cli(root.path(), &["init"], None));
    assert_eq!(initial["activation"], "none");
    assert_eq!(initial["changes"], serde_json::json!([]));
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    let first = store.load().unwrap();
    success(&cli(
        root.path(),
        &["edit", "--stdin"],
        Some(&format!("# keep this note\n{}", first.toml)),
    ));

    let set = receipt(&cli(root.path(), &["set", "ui.tui_mode", "regular"], None));
    assert_eq!(set["activation"], "client");
    assert_eq!(
        set["changes"],
        serde_json::json!([{"path": "ui.tui_mode", "class": "client"}])
    );
    let dotted = receipt(&cli(
        root.path(),
        &["set", "thinking.models.\"qwen3.5\"", "low"],
        None,
    ));
    assert_eq!(
        dotted["changes"],
        serde_json::json!([{"path": "thinking.models.\"qwen3.5\"", "class": "next_turn"}])
    );
    let prompt = receipt(&cli(root.path(), &["set", "system_prompt", "true"], None));
    assert_eq!(prompt["activation"], "next_turn");
    let context = receipt(&cli(
        root.path(),
        &["set", "context.auto_compaction", "false"],
        None,
    ));
    assert_eq!(
        context["changes"],
        serde_json::json!([{"path": "context.auto_compaction", "class": "next_turn"}])
    );
    let switch = receipt(&cli(
        root.path(),
        &["set", "lightpanda_idle_timeout_seconds", "90"],
        None,
    ));
    assert_eq!(switch["activation"], "next_daemon_start");
    let browser = receipt(&cli(root.path(), &["set", "lightpanda", "false"], None));
    assert_eq!(browser["activation"], "immediate");
    assert_eq!(
        browser["changes"],
        serde_json::json!([{"path": "lightpanda", "class": "immediate"}])
    );
    // A tool exclusion reaches every chat at its next check.
    let excluded = receipt(&cli(
        root.path(),
        &["set", "tools.exclude", r#"["bash"]"#],
        None,
    ));
    assert_eq!(excluded["activation"], "immediate");
    assert_eq!(
        excluded["changes"],
        serde_json::json!([{"path": "tools.exclude", "class": "immediate"}])
    );
    assert_eq!(store.load().unwrap().settings.tools.exclude, ["bash"]);
    success(&cli(
        root.path(),
        &["set", "tools.exclude", "--unset"],
        None,
    ));
    assert!(store.load().unwrap().settings.tools.is_default());
    // The command the Pirate Face notice gives turns the fallback off for
    // the next model download, and setting it on again removes the key.
    let fallback = receipt(&cli(
        root.path(),
        &["set", "pirate_face_fallback", "false"],
        None,
    ));
    assert_eq!(fallback["activation"], "next_use");
    assert_eq!(
        fallback["changes"],
        serde_json::json!([{"path": "pirate_face_fallback", "class": "next_use"}])
    );
    let off = store.load().unwrap();
    assert!(!off.settings.pirate_face_fallback);
    assert!(off.toml.contains("pirate_face_fallback = false\n"));
    success(&cli(
        root.path(),
        &["set", "pirate_face_fallback", "true"],
        None,
    ));
    let on = store.load().unwrap();
    assert!(on.settings.pirate_face_fallback);
    assert!(!on.toml.contains("pirate_face_fallback"));
    success(&cli(
        root.path(),
        &["set", "pirate_face_fallback", "false"],
        None,
    ));
    // The next failed model request reads the retry policy, with no
    // restart; only the key that differs from its default is written.
    let retry = receipt(&cli(root.path(), &["set", "retry.enabled", "false"], None));
    assert_eq!(retry["activation"], "next_use");
    assert_eq!(
        retry["changes"],
        serde_json::json!([{"path": "retry.enabled", "class": "next_use"}])
    );
    assert!(
        store
            .load()
            .unwrap()
            .toml
            .contains("[retry]\nenabled = false\n")
    );

    let saved = store.load().unwrap();
    assert!(saved.toml.starts_with("# keep this note\n"));
    assert!(!saved.settings.pirate_face_fallback);
    assert_eq!(saved.settings.ui.tui_mode, quip_types::TuiMode::Regular);
    assert_eq!(saved.settings.thinking.models["qwen3.5"], "low");
    assert_eq!(saved.settings.system_prompt, "true");
    assert!(!saved.settings.context.auto_compaction);
    assert_eq!(saved.settings.lightpanda_idle_timeout_seconds, 90);
    assert!(!saved.settings.lightpanda);
    assert!(!saved.settings.retry.enabled);

    // The daemon starts a browser only from an executable, so turning the
    // switch on without one says what it needs, as /settings does. Other
    // receipts have no notes.
    assert!(browser.get("notes").is_none(), "{browser}");
    let on = receipt(&cli(root.path(), &["set", "lightpanda", "true"], None));
    assert_eq!(on["activation"], "immediate");
    let notes = on["notes"].as_array().unwrap();
    assert_eq!(notes.len(), 1, "{on}");
    let note = notes[0].as_str().unwrap().to_owned();
    assert!(
        note.contains("no lightpanda_executable") && note.contains("quip setup"),
        "{note}"
    );
    success(&cli(root.path(), &["set", "lightpanda", "false"], None));
    let executable = receipt(&cli(
        root.path(),
        &[
            "set",
            "lightpanda_executable",
            "/opt/lightpanda/bin/lightpanda",
        ],
        None,
    ));
    assert!(executable.get("notes").is_none(), "{executable}");
    let on = receipt(&cli(root.path(), &["set", "lightpanda", "true"], None));
    assert!(on.get("notes").is_none(), "{on}");
    let removed = receipt(&cli(
        root.path(),
        &["set", "lightpanda_executable", "--unset"],
        None,
    ));
    assert_eq!(removed["activation"], "next_daemon_start");
    assert_eq!(removed["notes"], serde_json::json!([note]), "{removed}");

    let unset = receipt(&cli(root.path(), &["set", "ui.tui_mode", "--unset"], None));
    assert_eq!(unset["changes"][0]["path"], "ui.tui_mode");
    assert_eq!(
        store.load().unwrap().settings.ui.tui_mode,
        quip_types::TuiMode::Fullscreen
    );

    // A stale stamp, a managed key and a bad value all leave the file alone.
    let current = store.load().unwrap();
    let revision = first.stamp.revision.to_string();
    for arguments in [
        vec![
            "set",
            "goals.resume_after_restart",
            "false",
            "--expected-revision",
            &revision,
            "--expected-digest",
            &first.stamp.digest,
        ],
        vec!["set", "revision", "99"],
        vec!["set", "context.reserve_tokens", "private-sentinel-value"],
        vec!["set", "ui.theme", "dark"],
        vec!["set", "ui.tui_mode"],
        vec!["set", "thinking", "--unset"],
        vec!["set", "ui.tui_mdoe", "--unset"],
    ] {
        let output = cli(root.path(), &arguments, None);
        assert!(!output.status.success(), "{arguments:?}");
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private-sentinel-value"));
        assert_eq!(store.load().unwrap().toml, current.toml);
    }
}

struct Daemon(std::process::Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Daemon {
    fn start(root: &Path) -> Self {
        Self::start_with(root, &[])
    }

    /// A foreground daemon given `overrides` on its command line.
    fn start_with(root: &Path, overrides: &[&str]) -> Self {
        let socket = root.join("state").join("daemon.sock");
        let mut daemon = Self(
            Command::new(env!("CARGO_BIN_EXE_quip"))
                .env("HOME", root)
                .env_remove("SHELL")
                .arg("--state-dir")
                .arg(root.join("state"))
                .arg("--config-dir")
                .arg(root.join("config"))
                .args(["daemon", "run"])
                .args(overrides)
                .current_dir(root)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
        while std::os::unix::net::UnixStream::connect(&socket).is_err() {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "daemon exited before binding"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "daemon socket did not appear"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        daemon
    }
}

fn applied(root: &Path) -> (Option<i32>, serde_json::Value) {
    let output = cli(root, &["apply"], None);
    (
        output.status.code(),
        serde_json::from_slice(&output.stdout).unwrap_or_default(),
    )
}

#[test]
fn apply_reports_hot_saves_as_applied_and_startup_settings_as_pending() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let output = cli(root.path(), &["apply"], None);
    assert!(!output.status.success(), "no settings file yet");
    success(&cli(root.path(), &["init"], None));
    let output = cli(root.path(), &["apply"], None);
    assert_eq!(output.status.code(), Some(8), "no daemon");
    assert!(String::from_utf8_lossy(&output.stderr).contains("no daemon answered"));

    let _daemon = Daemon::start(root.path());
    let (code, report) = applied(root.path());
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["applied"]["state"], "started");

    // A prompt change applies at the next turn, with no restart.
    let saved = receipt(&cli(
        root.path(),
        &["set", "system_prompt", "quip-private-prompt-sentinel"],
        None,
    ));
    let (code, report) = applied(root.path());
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["applied"]["state"], "applied_live");
    assert_eq!(report["live"]["hot"], saved["desired_stamp"]);
    let shown: serde_json::Value =
        serde_json::from_slice(&cli(root.path(), &["show", "--json"], None).stdout).unwrap();
    assert_eq!(shown["live"]["applied"]["state"], "applied_live");
    assert_eq!(shown["live"]["settings"]["hot"], saved["desired_stamp"]);
    assert_eq!(
        shown["applied_record"]["captured"]["revision"],
        shown["live"]["settings"]["structural"]["revision"]
    );

    // The agent permissions and the Lightpanda switch apply at the daemon's
    // next check, so it stays current.
    success(&cli(root.path(), &["permissions", "no-shell"], None));
    let browser = receipt(&cli(root.path(), &["set", "lightpanda", "false"], None));
    assert_eq!(browser["activation"], "immediate");
    let (code, report) = applied(root.path());
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["applied"]["state"], "applied_live");
    assert_eq!(report["live"]["hot"], browser["desired_stamp"]);
    assert!(report["live"].get("restart_pending").is_none(), "{report}");

    // A setting read only at startup waits for a restart, and it alone.
    receipt(&cli(
        root.path(),
        &["set", "lightpanda_idle_timeout_seconds", "5"],
        None,
    ));
    let output = cli(root.path(), &["apply"], None);
    assert_eq!(output.status.code(), Some(3));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["applied"]["state"], "restart_required");
    assert_eq!(
        report["applied"]["paths"],
        serde_json::json!(["lightpanda_idle_timeout_seconds"])
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("quip daemon restart"), "{stderr}");
    for text in [
        &stderr.to_string(),
        &String::from_utf8_lossy(&output.stdout).to_string(),
    ] {
        assert!(!text.contains("quip-private-prompt-sentinel"));
    }
}

/// A daemon run with an override of `[execution]` reads the agent
/// permissions from the file as any other does, so it reports a permission
/// change in effect; only its overrides keep the saved settings from being
/// applied, as they did before the change.
#[test]
fn apply_reports_a_permission_change_in_effect_on_a_daemon_run_with_overrides() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    success(&cli(root.path(), &["init"], None));
    let _daemon = Daemon::start_with(
        root.path(),
        &["--endpoint", "http://127.0.0.1:1/v1/chat/completions"],
    );
    let in_effect = serde_json::json!({"state": "overrides", "changes_applied": true});
    let (code, report) = applied(root.path());
    assert_eq!(code, Some(3), "{report}");
    assert_eq!(report["applied"], in_effect);

    success(&cli(root.path(), &["permissions", "no-shell"], None));
    let output = cli(root.path(), &["apply"], None);
    assert_eq!(output.status.code(), Some(3));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["applied"], in_effect, "{report}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("every change saved since it started is in effect"),
        "{stderr}"
    );
    let doctor = Command::new(env!("CARGO_BIN_EXE_quip"))
        .env_remove("SHELL")
        .arg("--state-dir")
        .arg(root.path().join("state"))
        .arg("--config-dir")
        .arg(root.path().join("config"))
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    let doctor: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let check = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "applied_settings")
        .unwrap();
    assert_eq!(check["status"], "notice", "{check}");
    assert!(
        check["detail"]
            .as_str()
            .unwrap()
            .contains("with startup overrides and applied saved revision"),
        "{check}"
    );

    // A setting read only at startup is not.
    receipt(&cli(
        root.path(),
        &["set", "lightpanda_idle_timeout_seconds", "5"],
        None,
    ));
    let (code, report) = applied(root.path());
    assert_eq!(code, Some(3), "{report}");
    assert_eq!(
        report["applied"],
        serde_json::json!({"state": "overrides", "changes_applied": false})
    );
}

#[test]
fn apply_needs_a_fix_for_a_file_this_build_cannot_read() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    success(&cli(root.path(), &["init"], None));
    let path = root.path().join("config").join("settings.toml");
    let saved = std::fs::read_to_string(&path).unwrap();
    let invalid = "schema_version = 1\nrevision = 9\n[nope]\n";
    std::fs::write(&path, invalid).unwrap();
    let output = cli(root.path(), &["apply"], None);
    assert_eq!(output.status.code(), Some(3), "no daemon, invalid file");
    assert!(String::from_utf8_lossy(&output.stderr).contains("`nope`"));
    std::fs::write(&path, &saved).unwrap();

    let _daemon = Daemon::start(root.path());
    std::fs::write(&path, invalid).unwrap();
    let output = cli(root.path(), &["apply"], None);
    assert_eq!(output.status.code(), Some(3));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["desired_stamp"].is_null(), "{report}");
    assert_eq!(report["applied"]["state"], "invalid", "{report}");
    assert!(
        report["applied"]["error"]
            .as_str()
            .unwrap()
            .contains("`nope`")
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("keeps the settings it last read"));

    std::fs::remove_file(&path).unwrap();
    let (code, report) = applied(root.path());
    assert_eq!(code, Some(3), "{report}");
    assert_eq!(report["applied"]["state"], "invalid", "{report}");
    assert!(
        report["applied"]["error"]
            .as_str()
            .unwrap()
            .contains("removed")
    );
}

#[test]
fn a_daemon_started_without_a_file_applies_a_saved_prompt_live() {
    use std::os::unix::fs::DirBuilderExt;
    let root = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(root.path().join("config"))
        .unwrap();
    let _daemon = Daemon::start(root.path());
    let (code, report) = applied(root.path());
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["applied"]["state"], "started");

    success(&cli(root.path(), &["init"], None));
    let saved = receipt(&cli(
        root.path(),
        &["set", "system_prompt", "Use the project style."],
        None,
    ));
    assert_eq!(saved["activation"], "next_turn");
    let (code, report) = applied(root.path());
    assert_eq!(code, Some(0), "{report}");
    assert_eq!(report["applied"]["state"], "applied_live");
    assert_eq!(report["live"]["hot"], saved["desired_stamp"]);
}
