//! The real-binary offline gate (CP §19.3), opt-in and zero tokens:
//! calibration (CP §12.2) against an installed `codex`, for a model on the
//! Responses Lite shape and, when the catalog has one, a model that isn't.
//!
//! ```text
//! QUIP_CODEX_PIPE_REAL_CODEX=/path/to/codex \
//!     cargo test -p quip-models --all-features --test codex_pipe_real -- --nocapture
//! ```
//!
//! Without the variable the test passes at once. With it, everything runs
//! under temporary directories: the catalog comes from `codex debug models
//! --bundled` under a temporary `CODEX_HOME`, and calibration starts its
//! private `codex app-server` under another, with a cleared environment,
//! no credentials and a custom provider on Quip's loopback server. No real
//! `CODEX_HOME`, daemon or account is touched, and no model is called.
//!
//! Then, for each model, a thread started as the pipe starts one, on a
//! private `codex app-server` whose temporary `CODEX_HOME` holds a global
//! `AGENTS.md`, echoes an injected message after exactly the scaffold the
//! pre-flight audit expects (CP §12.1), each echo with the history metadata
//! the fake app-server and the goldens give that kind.
//!
//! On macOS, `codex` runs under `sandbox-exec` with every network
//! connection denied except to loopback and Unix sockets, so the gate also
//! checks that calibration needs nothing beyond loopback (CP §19.3's
//! assumption). Set `QUIP_CODEX_PIPE_REAL_UNSANDBOXED=1` to run it without.

use quip_codex_pipe::{
    CodexVersion, ConnectOptions, Connection, ServiceTier, ThreadConfig, ThreadEvent,
    ThreadNotification, ThreadStart,
    tools::{DynamicTool, ToolNamespace},
};
use quip_models::wire::codex_pipe::{
    CalibrationTarget, CatalogFile, HISTORY_METADATA, ImageDetail, PureCatalog, Scaffold, audit,
    calibrate, find_binary, history_name, is_echo_turn, tools_in_history,
};
use serde_json::{Value, json};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

const CODEX: &str = "QUIP_CODEX_PIPE_REAL_CODEX";
const UNSANDBOXED: &str = "QUIP_CODEX_PIPE_REAL_UNSANDBOXED";

/// Every outbound connection denied but loopback's and Unix sockets'.
const NO_NETWORK: &str = r#"(version 1)
(allow default)
(deny network-outbound)
(allow network-outbound (remote ip "localhost:*"))
(allow network-outbound (remote unix-socket))
"#;

/// `codex` with a cleared environment and a temporary `CODEX_HOME` under
/// `scratch`.
fn codex(binary: &Path, scratch: &Path) -> Command {
    for name in ["home", "user", "tmp"] {
        std::fs::create_dir_all(scratch.join(name)).unwrap();
    }
    let mut command = Command::new(binary);
    command
        .env_clear()
        .env("CODEX_HOME", scratch.join("home"))
        .env("HOME", scratch.join("user"))
        .env("TMPDIR", scratch.join("tmp"))
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C")
        .current_dir(scratch);
    command
}

fn version(binary: &Path, scratch: &Path) -> CodexVersion {
    let output = codex(binary, scratch).arg("--version").output().unwrap();
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .last()
        .and_then(CodexVersion::parse)
        .expect("codex --version reports a version")
}

/// The binary calibration runs: `binary` itself, or on macOS a script that
/// runs it without network beyond loopback.
fn sandboxed(binary: &Path, directory: &Path) -> PathBuf {
    let sandbox = Path::new("/usr/bin/sandbox-exec");
    if !cfg!(target_os = "macos") || !sandbox.exists() || std::env::var_os(UNSANDBOXED).is_some() {
        return binary.to_owned();
    }
    let profile = directory.join("no-network.sb");
    std::fs::write(&profile, NO_NETWORK).unwrap();
    let script = directory.join("codex");
    let quote = |path: &Path| format!("'{}'", path.display().to_string().replace('\'', "'\\''"));
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nexec {} -f {} {} \"$@\"\n",
            quote(sandbox),
            quote(&profile),
            quote(binary)
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    script
}

/// The fields of the history metadata the fake app-server and the goldens
/// give an injected item or scaffold echo, sorted, and the content kind of
/// a message: the turn on every message, call, output and reasoning item; a
/// creation time on every message but an assistant one and on every
/// output; content kinds on a message, and their provenance on Codex's own
/// records (the system prompt, the global `AGENTS.md`). Tool declarations
/// carry none.
fn modelled_metadata(echo: &Value) -> (Vec<&'static str>, Option<&'static str>) {
    let text = echo["content"][0]["text"].as_str().unwrap_or_default();
    match (echo["type"].as_str(), echo["role"].as_str()) {
        (Some("additional_tools"), _) => (Vec::new(), None),
        (Some("message"), Some("developer")) => (
            vec![
                "content_item_kinds",
                "content_item_metadata",
                "create_time",
                "turn_id",
            ],
            Some("model.base_instructions"),
        ),
        (Some("message"), Some("user")) if text.starts_with("# AGENTS.md instructions") => (
            vec![
                "content_item_kinds",
                "content_item_metadata",
                "create_time",
                "turn_id",
            ],
            Some("agents_md.instructions"),
        ),
        (Some("message"), Some("assistant")) => {
            (vec!["content_item_kinds", "turn_id"], Some("unknown"))
        }
        (Some("message"), _) => (
            vec!["content_item_kinds", "create_time", "turn_id"],
            Some("unknown"),
        ),
        (Some("function_call_output"), _) => (vec!["create_time", "turn_id"], None),
        _ => (vec!["turn_id"], None),
    }
}

/// A thread on `model`, started as the pipe starts one on a custom
/// provider, on a private `codex app-server` under `scratch` whose home
/// holds a global `AGENTS.md`: the echoes of one injected message must be
/// the scaffold the audit expects, then the message.
async fn scaffold_matches(binary: &Path, catalog: &CatalogFile, model: &str, scratch: &Path) {
    let home = scratch.join("home");
    let neutral = scratch.join("neutral");
    std::fs::create_dir_all(&neutral).unwrap();
    let mut command = tokio::process::Command::from(codex(binary, scratch));
    std::fs::write(home.join("AGENTS.md"), "Gate instructions.\n").unwrap();
    // Nothing samples: the provider's port is never reached.
    std::fs::write(
        home.join("config.toml"),
        "model_provider = \"quip-gate\"\n[features]\nplugins = false\napps = false\n\
         [model_providers.quip-gate]\nname = \"Quip gate\"\n\
         base_url = \"http://127.0.0.1:9/v1\"\nwire_api = \"responses\"\n",
    )
    .unwrap();
    command
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let connection =
        Connection::over_stdio(stdout, stdin, &home, ConnectOptions::new("0.0.0-gate"))
            .await
            .unwrap();
    let tools = ToolNamespace::new(["write", "read"].map(|name| DynamicTool {
        name: name.into(),
        description: format!("The gate's {name}."),
        input_schema: json!({"type": "object", "properties": {}}),
    }))
    .unwrap();
    let base_instructions = "You are Quip's real-binary gate.";
    let (started, mut events) = connection
        .thread_start(ThreadStart {
            model: model.into(),
            model_provider: "quip-gate".into(),
            cwd: neutral,
            base_instructions: base_instructions.into(),
            service_tier: ServiceTier::Clear,
            tools,
            config: ThreadConfig {
                model_catalog: Some(catalog.path().to_owned()),
                custom_provider: Some("quip-gate".into()),
                ..ThreadConfig::default()
            },
            raw_events: true,
        })
        .await
        .unwrap();
    assert_eq!(started.instruction_sources.len(), 1, "{model}");
    let message = json!({"type": "message", "role": "user",
                         "content": [{"type": "input_text", "text": "Hello, gate."}]});
    connection
        .inject_items(&started.thread_id, vec![message.clone()])
        .await
        .unwrap();
    let mut echoes = Vec::new();
    while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
        if let ThreadEvent::Notification(ThreadNotification::RawItemCompleted { turn_id, item }) =
            event
            && is_echo_turn(&turn_id)
        {
            echoes.push(item);
        }
    }
    let mut names = vec![history_name("read"), history_name("write")];
    names.sort();
    let scaffold = Scaffold {
        base_instructions,
        tools: names,
        in_history: tools_in_history(catalog.lite(model), "quip-gate"),
        agents: true,
    };
    let kinds: Vec<(Value, Value)> = echoes
        .iter()
        .map(|echo| (echo["type"].clone(), echo["role"].clone()))
        .collect();
    assert_eq!(echoes.len(), scaffold.len() + 1, "{model}: {kinds:?}");
    let detail = catalog.image_detail(model);
    assert_eq!(
        audit(&echoes, Some(&scaffold), &[message], detail),
        Ok(()),
        "{model}: {kinds:?}"
    );
    for echo in &echoes {
        let metadata = echo.get(HISTORY_METADATA);
        let mut fields: Vec<&str> = metadata
            .and_then(Value::as_object)
            .map(|metadata| metadata.keys().map(String::as_str).collect())
            .unwrap_or_default();
        fields.sort_unstable();
        let (expected, kind) = modelled_metadata(echo);
        assert_eq!(fields, expected, "{model}: {:?}", echo["type"]);
        if let Some(kind) = kind {
            assert_eq!(
                metadata.map(|metadata| &metadata["content_item_kinds"][0]),
                Some(&json!(kind)),
                "{model}"
            );
        }
        if let Some(metadata) = metadata {
            let turn = metadata["turn_id"].as_str().unwrap_or_default();
            assert!(turn.starts_with("auto-compact-"), "{model}: {turn}");
        }
    }
    connection.close();
    drop(child);
}

#[tokio::test(flavor = "multi_thread")]
async fn calibration_passes_against_the_installed_codex() {
    let Some(binary) = std::env::var_os(CODEX).map(PathBuf::from) else {
        eprintln!("{CODEX} isn't set; the real-binary gate is skipped");
        return;
    };
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path().join("state");
    let scratch = directory.path().join("scratch");
    let version = version(&binary, &directory.path().join("version"));
    let bundled = codex(&binary, &directory.path().join("catalog"))
        .args(["debug", "models", "--bundled"])
        .output()
        .unwrap();
    assert!(bundled.status.success(), "codex debug models --bundled");
    let catalog: Value = serde_json::from_slice(&bundled.stdout).unwrap();
    let entries = catalog["models"].as_array().cloned().unwrap_or_default();
    let first = |lite: bool| {
        entries
            .iter()
            .find(|entry| entry["use_responses_lite"].as_bool().unwrap_or(false) == lite)
            .and_then(|entry| entry["slug"].as_str())
            .map(str::to_owned)
    };
    let models: Vec<String> = [first(true), first(false)].into_iter().flatten().collect();
    assert!(!models.is_empty(), "the bundled catalog lists no model");

    let runner = sandboxed(&binary, directory.path());
    let found = find_binary(Some(&runner), None, &version, &scratch)
        .await
        .expect("the binary reports its version");
    for model in &models {
        let pure = PureCatalog::build(&bundled.stdout, &[model]).unwrap();
        let file = pure.write(&state.join("catalog")).unwrap();
        let target = CalibrationTarget {
            catalog: file.path(),
            model,
            lite: file.lite(model),
            original_detail: file.original_detail(model),
            client_version: "0.0.0-real-binary-gate",
        };
        let record = calibrate(&found, target, &scratch).await;
        eprintln!(
            "codex {version}, {model} (lite: {}): {record:?}",
            file.lite(model)
        );
        assert!(record.passed, "{model}: {:?}", record.failures);
        assert!(record.raw_events, "{model}");
        assert_eq!(file.image_detail(model), ImageDetail::Original);
        scaffold_matches(
            &runner,
            &file,
            model,
            &directory.path().join(format!("scaffold-{model}")),
        )
        .await;
    }
}
