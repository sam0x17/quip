//! `--list-models` against a scripted daemon, and from the saved settings
//! when no daemon answers. It prints the upstream table, the model flags'
//! diagnostics first, and exits 0 before any input is read.

use super::*;
use quip_runtime::{
    RuntimePaths,
    settings::{AuthReference, ExecutionSettings, ExternalQwenSettings, Settings, SettingsStore},
};

const LEVELS: [ReasoningLevel; 3] = [
    ReasoningLevel::Off,
    ReasoningLevel::Low,
    ReasoningLevel::High,
];

fn model(provider: &str, id: &str, context: u64, output: u32, images: bool) -> ChatModel {
    ChatModel {
        id: id.into(),
        name: id.into(),
        provider: provider.into(),
        thinking_levels: LEVELS.to_vec(),
        context_tokens: context,
        output_tokens: output,
        images,
        ..ChatModel::default()
    }
}

/// The daemon's order, which the table does not keep.
fn catalog() -> ChatModelCatalog {
    ChatModelCatalog {
        models: vec![
            model("oMLX", "qwen4-standard", 1_048_576, 32_768, true),
            model("llama.cpp", "qwen4-standard", 32_768, 4_096, true),
            ChatModel {
                thinking_levels: Vec::new(),
                ..model("OpenAI-compatible", "plain", 200_000, 25_000, false)
            },
            model("oMLX", "qwen4-abliterated", 1_048_576, 32_768, true),
        ],
        default_model: Some("qwen4-standard".into()),
    }
}

// Every cell is padded to its column's width, the last one too.
const TABLE: &str = "provider           model              context  max-out  thinking  images\n\
                     llama.cpp          qwen4-standard     32.8K    4.1K     yes       yes   \n\
                     oMLX               qwen4-abliterated  1.0M     32.8K    yes       yes   \n\
                     oMLX               qwen4-standard     1.0M     32.8K    yes       yes   \n\
                     OpenAI-compatible  plain              200K     25K      no        no    \n";

/// Answers one catalog request, then expects the client to hang up.
fn serve(listener: &UnixListener, result: Result<ServerResult, ProtocolError>) {
    let mut stream = accept(listener);
    let request = read(&mut stream);
    assert!(matches!(request.action, ClientAction::ListChatModels));
    serde_json::to_writer(
        stream.get_mut(),
        &ServerResponse {
            version: PROTOCOL_VERSION,
            request_id: request.request_id,
            result,
        },
    )
    .unwrap();
    stream.get_mut().write_all(b"\n").unwrap();
    let mut rest = String::new();
    assert_eq!(stream.read_line(&mut rest).unwrap(), 0, "{rest}");
}

fn list(fixture: Fixture, flags: &[&str]) -> (std::process::Output, Fixture) {
    let mut command = fixture.base_command();
    command.args(flags);
    let server = std::thread::spawn(move || {
        serve(
            &fixture.listener,
            Ok(ServerResult::ChatModelCatalog(catalog())),
        );
        fixture
    });
    let output = command.output().unwrap();
    (output, server.join().unwrap())
}

#[test]
fn the_daemons_models_are_listed_in_the_upstream_table() {
    let (output, _) = list(Fixture::new(), &["--list-models"]);
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), TABLE);
    assert!(output.stderr.is_empty());

    // The next argument is the search, and a prompt after it is ignored.
    let (output, _) = list(
        Fixture::new(),
        &["--list-models", "omlx standard", "a prompt"],
    );
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "provider  model           context  max-out  thinking  images\n\
         oMLX      qwen4-standard  1.0M     32.8K    yes       yes   \n"
    );
    let (output, _) = list(Fixture::new(), &["resume", "--list-models", "nosuch"]);
    assert!(output.status.success());
    assert_eq!(output.stdout, b"No models matching \"nosuch\"\n");
}

#[test]
fn print_mode_lists_the_models_without_reading_stdin() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command
        .args(["-p", "--list-models", "plain"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let server = std::thread::spawn(move || {
        serve(
            &fixture.listener,
            Ok(ServerResult::ChatModelCatalog(catalog())),
        );
    });
    let mut child = command.spawn().unwrap();
    // Stdin stays open: reading it would block until the deadline.
    let stdin = child.stdin.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "quip waited for stdin");
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(stdin);
    server.join().unwrap();
    let (mut stdout, mut stderr) = (String::new(), String::new());
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(status.success());
    // Stdout belongs to the answer in print mode, so the table goes to
    // stderr, as it does with --json.
    assert!(stdout.is_empty(), "{stdout}");
    assert_eq!(
        stderr,
        "provider           model  context  max-out  thinking  images\n\
         OpenAI-compatible  plain  200K     25K      no        no    \n"
    );
    let (output, _) = list(Fixture::new(), &["--list-models", "--json"]);
    assert!(output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(String::from_utf8(output.stderr).unwrap(), TABLE);
}

#[test]
fn model_flag_diagnostics_print_before_the_list_which_still_exits_0() {
    let (output, fixture) = list(
        Fixture::new(),
        &[
            "--thinking",
            "bogus",
            "--model",
            "nosuch",
            "--models",
            "nomatch*",
            "--list-models",
        ],
    );
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), TABLE);
    // The scope's warnings come before the model's error, as the
    // reference orders its startup diagnostics.
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "Warning: Invalid thinking level \"bogus\". Valid values: off, minimal, low, medium, high, xhigh, max\n\
         Warning: No models match pattern \"nomatch*\"\n\
         Error: Model \"nosuch\" not found. Use --list-models to see available models.\n"
    );
    // One connection, for the catalog.
    assert_eq!(
        fixture.listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn offline(state: &std::path::Path, config: &std::path::Path) -> std::process::Output {
    ProcessCommand::new(env!("CARGO_BIN_EXE_quip"))
        .env_remove("HOME")
        .env_remove("QUIP_FIXTURE_UNSET_CREDENTIAL")
        .stdin(Stdio::null())
        .arg("--state-dir")
        .arg(state)
        .arg("--config-dir")
        .arg(config)
        .arg("--list-models")
        .output()
        .unwrap()
}

#[test]
fn without_a_daemon_the_settings_models_are_listed() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();

    // Neither settings nor a daemon: nothing to list, and nothing created.
    let output = offline(&paths.state, &paths.config);
    assert!(output.status.success());
    assert_eq!(
        output.stdout,
        b"No models available. Run quip setup to configure a model.\n"
    );
    assert!(output.stderr.is_empty());
    assert_eq!(directory.path().read_dir().unwrap().count(), 0);

    // The endpoint's credential is never resolved for the list.
    SettingsStore::open(&paths.config)
        .unwrap()
        .initialize(Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                endpoint: "http://127.0.0.1:9/v1/chat/completions".into(),
                model: "primary".into(),
                additional_models: vec!["alternate".into()],
                context_tokens: 200_000,
                output_tokens: 32_768,
                auth: Some(AuthReference::Environment {
                    name: "QUIP_FIXTURE_UNSET_CREDENTIAL".into(),
                }),
                ..ExternalQwenSettings::default()
            }),
            ..Settings::default()
        })
        .unwrap();
    let output = offline(&paths.state, &paths.config);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "provider           model      context  max-out  thinking  images\n\
         OpenAI-compatible  alternate  200K     25K      yes       yes   \n\
         OpenAI-compatible  primary    200K     25K      yes       yes   \n"
    );
    assert!(output.stderr.is_empty());
    assert!(!paths.state.exists());

    // Unreadable settings list nothing, with a warning that names no value.
    std::fs::write(
        paths.config.join("settings.toml"),
        "system_prompt = 'quip-private-malformed",
    )
    .unwrap();
    let output = offline(&paths.state, &paths.config);
    assert!(output.status.success());
    assert_eq!(
        output.stdout,
        b"No models available. Run quip setup to configure a model.\n"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.starts_with("Warning: Could not read the settings: "),
        "{stderr}"
    );
    assert!(!stderr.contains("quip-private"), "{stderr}");
}

#[test]
fn a_daemon_error_warns_and_lists_the_settings_models_instead() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command.args(["--list-models"]);
    let server = std::thread::spawn(move || {
        serve(
            &fixture.listener,
            Err(ProtocolError::new(ErrorCode::Busy, "fixture refusal")),
        );
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "Warning: Could not read the daemon's models: Busy: fixture refusal. \
         Listing the models in the settings instead.\n"
    );
    // The fixture's config directory has no settings.
    assert_eq!(
        output.stdout,
        b"No models available. Run quip setup to configure a model.\n"
    );
}
