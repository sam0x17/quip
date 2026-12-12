#![cfg(all(feature = "client", feature = "server"))]
//! Claude Code and Codex exports through a running daemon, written into
//! temporary homes, with the fake CLIs on `PATH`. Synthetic chats only.

use quip_agent::interchange::plan::ITEM_RESERVE;
use quip_external_session::{
    claude::{read as claude_read, slug_for},
    codex::read as codex_read,
};
use quip_runtime::{
    Client, EnvironmentStore, RuntimeError, RuntimePaths,
    interchange_client::{
        Destination, EnvView, ExternalAgent, ExternalExportError, ExternalExportOptions,
        ExternalExportRequestOptions, ProcessSpawner, ResolvedExport, export_report,
        prepare_external_export, resolve_export_target, resume_command, write_external_export,
    },
    serve,
};
use quip_types::*;
use serde_json::json;
use std::{
    ffi::OsString,
    fs,
    future::Future,
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tempfile::TempDir;
use tokio::{
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

const FAKE_CLAUDE: &str = include_str!("../../../fixtures/fake-cli/claude");
const FAKE_CODEX: &str = include_str!("../../../fixtures/fake-cli/codex");
const SENTINEL: &str = "quip-export-sentinel-Hq4Zt8Lw2Mx6Pv9R";
/// 2026-12-09T14:00:00Z.
const CREATED: TimestampMs = 1_796_824_800_000;
const RECENT_THREAD: &str = "0199a0b1-7c2d-7e3f-8a4b-5c6d7e8f9a0b";

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(60), future)
        .await
        .expect("local daemon operation must finish within a minute")
}

struct Daemon {
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<quip_runtime::Result<()>>>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

impl Daemon {
    async fn stop(mut self) {
        self.shutdown.take().unwrap().send(()).unwrap();
        bounded(self.task.take().unwrap()).await.unwrap().unwrap();
    }
}

struct Fixture {
    _directory: TempDir,
    root: PathBuf,
    paths: RuntimePaths,
    work: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .prefix("quip-export-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        for name in [
            "state", "config", "work", "home", "claude", "codex", "tmp", "bin",
        ] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(root.join(name))
                .unwrap();
        }
        for (name, script) in [("claude", FAKE_CLAUDE), ("codex", FAKE_CODEX)] {
            let path = root.join("bin").join(name);
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let paths = RuntimePaths::new(root.join("state"), root.join("config")).unwrap();
        Self {
            _directory: directory,
            work: root.join("work"),
            root,
            paths,
        }
    }

    fn env(&self) -> EnvView {
        let root = &self.root;
        EnvView::from_vars([
            (OsString::from("HOME"), root.join("home").into_os_string()),
            (
                OsString::from("CLAUDE_CONFIG_DIR"),
                root.join("claude").into_os_string(),
            ),
            (
                OsString::from("CODEX_HOME"),
                root.join("codex").into_os_string(),
            ),
            (
                OsString::from("PATH"),
                format!("{}:/usr/bin:/bin", root.join("bin").display()).into(),
            ),
            (
                OsString::from("FAKE_CLI_LOG"),
                root.join("cli.log").into_os_string(),
            ),
        ])
    }

    fn resolve_with(
        &self,
        env: &EnvView,
        agent: ExternalAgent,
        codex_provider: Option<&str>,
    ) -> Result<ResolvedExport, ExternalExportError> {
        let options = ExternalExportOptions {
            agent,
            model: None,
            codex_provider: codex_provider.map(str::to_owned),
            utc_offset_seconds: -5 * 3_600,
        };
        let spawner = ProcessSpawner::new(self.root.join("tmp"));
        resolve_export_target(env, &options, &self.work, &self.paths, &spawner)
    }

    fn resolve(&self, agent: ExternalAgent) -> ResolvedExport {
        self.resolve_with(&self.env(), agent, None).unwrap()
    }

    /// `(program, home, arguments)` for each fake CLI run.
    fn invocations(&self) -> Vec<(String, PathBuf, String)> {
        fs::read_to_string(self.root.join("cli.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let fields: Vec<&str> = line.split('\t').collect();
                let home = fields[1].split_once('=').unwrap().1;
                (fields[0].into(), PathBuf::from(home), fields[2].into())
            })
            .collect()
    }

    fn staged(&self) -> usize {
        fs::read_dir(self.paths.state.join("transfers"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    }

    fn environment(&self, variables: &[(&str, &str)]) -> EnvironmentId {
        EnvironmentStore::open(&self.paths.state)
            .unwrap()
            .save(
                variables
                    .iter()
                    .map(|(name, value)| (OsString::from(name), OsString::from(value))),
            )
            .unwrap()
    }

    async fn start(&self) -> (Daemon, Client) {
        let (shutdown, receiver) = oneshot::channel();
        let task = tokio::spawn(serve(self.paths.clone(), async {
            let _ = receiver.await;
        }));
        let mut daemon = Daemon {
            shutdown: Some(shutdown),
            task: Some(task),
        };
        let client = bounded(async {
            loop {
                match Client::connect(&self.paths).await {
                    Ok(client) => break client,
                    Err(RuntimeError::Io(error))
                        if matches!(
                            error.kind(),
                            ErrorKind::NotFound | ErrorKind::ConnectionRefused
                        ) => {}
                    Err(error) => panic!("cannot connect to test daemon: {error}"),
                }
                if daemon.task.as_ref().unwrap().is_finished() {
                    let result = daemon.task.take().unwrap().await;
                    panic!("test daemon exited before accepting clients: {result:?}");
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        (daemon, client)
    }
}

async fn execute(client: &mut Client, command: Command) -> CommandResult {
    match bounded(
        client.request(ClientAction::Execute(Box::new(CommandRequest::new(
            command,
        )))),
    )
    .await
    .unwrap()
    {
        ServerResult::Command(outcome) => outcome.result,
        other => panic!("unexpected {other:?}"),
    }
}

async fn append(
    client: &mut Client,
    session: SessionId,
    payload: NodePayload,
    lease: Option<RunLease>,
) -> NodeId {
    let ServerResult::Session(current) = bounded(client.request(ClientAction::GetSession {
        session_id: session,
    }))
    .await
    .unwrap() else {
        panic!("expected a session");
    };
    let ServerResult::Branch(branch) = bounded(client.request(ClientAction::GetBranch {
        branch_id: current.active_branch,
    }))
    .await
    .unwrap() else {
        panic!("expected a branch");
    };
    let id = NodeId::new();
    execute(
        client,
        Command::AppendNode {
            session_id: session,
            branch_id: branch.id,
            expected_revision: branch.context_revision,
            id,
            payload,
            lease,
            consume_mail: None,
        },
    )
    .await;
    id
}

fn text(role: Role, text: &str) -> NodePayload {
    NodePayload::Message(Message::text(role, text))
}

fn call(id: &str, command: &str) -> NodePayload {
    NodePayload::Message(Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::text("Checking."),
            ContentBlock::ToolCall {
                call_id: id.into(),
                name: "bash".into(),
                arguments: json!({"command": command}),
                item: None,
            },
        ],
        tool_call_id: None,
        model: None,
        usage: None,
    })
}

fn output(id: &str, text: &str) -> NodePayload {
    NodePayload::Message(Message {
        role: Role::Tool,
        content: vec![ContentBlock::text(text)],
        tool_call_id: Some(id.into()),
        model: None,
        usage: None,
    })
}

struct Chat {
    session: Session,
    first_answer: NodeId,
}

/// A chat whose snapshot holds a credential, and whose name and history hold
/// it too: the history as the output of a tool that printed the environment
/// it ran with.
async fn chat(fixture: &Fixture, client: &mut Client) -> Chat {
    let environment =
        fixture.environment(&[("ANTHROPIC_API_KEY", SENTINEL), ("PATH", "/usr/bin:/bin")]);
    let CommandResult::Session(session) = execute(
        client,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: fixture.work.to_str().unwrap().into(),
            name: format!("Export check {SENTINEL}"),
            environment: Some(environment),
            tools: None,
        },
    )
    .await
    else {
        panic!("expected a session");
    };
    let id = session.id;
    append(client, id, text(Role::User, "Show the environment."), None).await;
    append(client, id, call("call_env", "env"), None).await;
    append(
        client,
        id,
        output(
            "call_env",
            &format!("PATH=/usr/bin:/bin\nANTHROPIC_API_KEY={SENTINEL}\nHOME=/home/u\n"),
        ),
        None,
    )
    .await;
    let first_answer = append(
        client,
        id,
        text(
            Role::Assistant,
            "The environment holds PATH, HOME and a key.",
        ),
        None,
    )
    .await;
    append(
        client,
        id,
        text(Role::User, "Summarize the work so far."),
        None,
    )
    .await;
    append(
        client,
        id,
        text(Role::Assistant, "One command ran: env."),
        None,
    )
    .await;
    Chat {
        session,
        first_answer,
    }
}

fn request(session: SessionId, command_id: CommandId) -> ExternalExportRequestOptions {
    ExternalExportRequestOptions {
        session_id: session,
        node: None,
        policy: FitPolicy::default(),
        command_id,
        created_at: CREATED,
        from_chat: false,
    }
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

#[tokio::test]
async fn claude_exports_write_a_new_session_once_and_retries_write_nothing() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = chat(&fixture, &mut client).await;
    let resolved = fixture.resolve(ExternalAgent::ClaudeCode);
    let ExternalTarget::ClaudeCode {
        version,
        git_branch,
        model,
        ..
    } = &resolved.target
    else {
        panic!("expected a Claude target");
    };
    // The fake CLI answered from an empty home; nothing else was run.
    assert_eq!(version.as_deref(), Some("2.1.341"));
    assert_eq!(*git_branch, None);
    assert_eq!(*model, None);
    let runs = fixture.invocations();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(
        (runs[0].0.as_str(), runs[0].2.as_str()),
        ("claude", "--version")
    );
    assert!(runs[0].1.starts_with(fixture.root.join("tmp")));
    assert!(!runs[0].1.exists(), "the temporary home is removed");
    let slug_dir = fixture
        .root
        .join("claude/projects")
        .join(slug_for(fixture.work.to_str().unwrap()));
    assert_eq!(
        resolved.destination,
        Destination::Claude {
            dir: slug_dir.clone(),
            fallback: false
        }
    );

    let dry = bounded(prepare_external_export(
        &mut client,
        &resolved,
        request(chat.session.id, CommandId::new()),
        true,
    ))
    .await
    .unwrap();
    assert!(!dry.staged);
    assert_eq!(fixture.staged(), 0);
    // The default model has a 1M context and a 400K working window.
    assert_eq!(dry.fit.budget_tokens, 160_500);

    let command = CommandId::new();
    let prepared = bounded(prepare_external_export(
        &mut client,
        &resolved,
        request(chat.session.id, command),
        false,
    ))
    .await
    .unwrap();
    assert_eq!(
        prepared.fit, dry.fit,
        "a dry run plans what the export writes"
    );
    assert_eq!(prepared.turns, 2);
    assert!(!prepared.in_flight_excluded);
    assert!(prepared.redactions >= 1);
    let written = bounded(write_external_export(&mut client, &resolved, &prepared))
        .await
        .unwrap();
    assert!(written.written);
    assert_eq!(
        written.path,
        slug_dir.join(format!("{}.jsonl", prepared.external_session_id))
    );
    assert_eq!(mode(&written.path), 0o600);
    assert_eq!(mode(&slug_dir), 0o700);
    assert_eq!(fixture.staged(), 0, "the staged bytes are discarded");
    let bytes = fs::read(&written.path).unwrap();
    assert!(!contains(&bytes, SENTINEL));
    assert!(contains(&bytes, "<redacted:ANTHROPIC_API_KEY>"));
    let transcript = claude_read::read(&bytes, &Default::default()).unwrap();
    assert_eq!(
        transcript.session_id.as_deref(),
        Some(prepared.external_session_id.as_str())
    );
    assert_eq!(transcript.cwd.as_deref(), fixture.work.to_str());
    assert_eq!(transcript.version.as_deref(), Some("2.1.341"));
    assert_eq!(
        transcript.title.as_deref(),
        Some("Quip: Export check <redacted:ANTHROPIC_API_KEY>")
    );
    assert!(!transcript.entries.is_empty());
    assert_eq!(
        resume_command(&resolved, &prepared, Some(&written)),
        ["claude", "--resume", prepared.external_session_id.as_str()]
    );
    let report = export_report(chat.session.id, &resolved, &prepared, Some(&written));
    assert_eq!(report["type"], "export_result");
    assert_eq!(report["target"], "claude");
    assert_eq!(report["written"], true);
    assert_eq!(report["fit"]["plan"], "verbatim");
    assert_eq!(report["resume_cwd"], fixture.work.to_str().unwrap());
    assert!(report.get("dry_run").is_none());
    let dry_report = export_report(chat.session.id, &resolved, &dry, None);
    assert_eq!(dry_report["dry_run"], true);
    assert!(dry_report.get("path").is_none());

    // The same command renders the same bytes and writes nothing.
    let retry = bounded(prepare_external_export(
        &mut client,
        &resolved,
        request(chat.session.id, command),
        false,
    ))
    .await
    .unwrap();
    assert_eq!(retry, prepared);
    let again = bounded(write_external_export(&mut client, &resolved, &retry))
        .await
        .unwrap();
    assert!(!again.written);
    assert_eq!(again.path, written.path);
    assert_eq!(fs::read(&written.path).unwrap(), bytes);

    // Other bytes under the same name are never written over.
    let mut later = request(chat.session.id, command);
    later.created_at += 1_000;
    let changed = bounded(prepare_external_export(
        &mut client,
        &resolved,
        later,
        false,
    ))
    .await
    .unwrap();
    assert_eq!(changed.file_name, prepared.file_name);
    assert_ne!(changed.sha256, prepared.sha256);
    let refused = bounded(write_external_export(&mut client, &resolved, &changed))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, ExternalExportError::Exists(_)),
        "{refused}"
    );
    assert!(!refused.is_refused() && !refused.is_not_found());
    assert_eq!(fs::read(&written.path).unwrap(), bytes);
    let names: Vec<_> = fs::read_dir(&slug_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1, "no temporary file is left: {names:?}");
    assert_eq!(fixture.invocations().len(), 1);
    drop(client);
    daemon.stop().await;
}

fn codex_config(fixture: &Fixture, text: &str) {
    let path = fixture.root.join("codex/config.toml");
    fs::write(&path, text).unwrap();
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

/// A rollout the user's Codex wrote with another provider.
fn recent_thread(fixture: &Fixture, provider: &str) {
    let dir = fixture.root.join("codex/sessions/2026/12/01");
    fs::create_dir_all(&dir).unwrap();
    let meta = json!({
        "timestamp": "2026-12-01T09:00:00.000Z",
        "type": "session_meta",
        "payload": {
            "id": RECENT_THREAD,
            "timestamp": "2026-12-01T09:00:00.000Z",
            "cwd": fixture.work.to_str().unwrap(),
            "originator": "codex_cli_rs",
            "cli_version": "0.175.0",
            "source": "cli",
            "model_provider": provider,
        },
    });
    fs::write(
        dir.join(format!("rollout-2026-12-01T09-00-00-{RECENT_THREAD}.jsonl")),
        format!("{meta}\n"),
    )
    .unwrap();
}

#[tokio::test]
async fn codex_exports_stamp_the_configured_provider_in_dated_folders() {
    let fixture = Fixture::new();
    codex_config(
        &fixture,
        "model_provider = \"lb\"\n[model_providers.lb]\nname = \"Local\"\n",
    );
    recent_thread(&fixture, "other");
    let (daemon, mut client) = fixture.start().await;
    let chat = chat(&fixture, &mut client).await;
    let resolved = fixture.resolve(ExternalAgent::Codex);
    let provider = resolved.provider.as_ref().unwrap();
    assert_eq!(provider.choice.id, "lb");
    assert_eq!(provider.recent_other.as_deref(), Some("other"));
    // The recent threads only warn; the configured provider is stamped.
    assert_eq!(resolved.warnings.len(), 1);
    assert!(
        resolved.warnings[0].contains("--codex-provider other"),
        "{:?}",
        resolved.warnings
    );
    let ExternalTarget::Codex {
        model_provider,
        cli_version,
        ..
    } = &resolved.target
    else {
        panic!("expected a Codex target");
    };
    assert_eq!(model_provider, "lb");
    assert_eq!(cli_version, "0.175.0");
    // The bundled catalog's two defaults disagree; the smaller window wins.
    assert_eq!(resolved.model, "fake-large");
    assert_eq!(resolved.model_source, "default (depends on login type)");
    assert_eq!(resolved.capacity.limit_tokens, 244_800);
    assert_eq!(resolved.capacity.item_cap, Some(4_000));
    let runs = fixture.invocations();
    let commands: Vec<&str> = runs.iter().map(|run| run.2.as_str()).collect();
    assert_eq!(commands, ["--version", "debug models --bundled"]);
    for (program, home, _) in &runs {
        assert_eq!(program, "codex");
        assert!(home.starts_with(fixture.root.join("tmp")));
        assert!(!home.exists(), "the temporary home is removed");
    }

    let dry = bounded(prepare_external_export(
        &mut client,
        &resolved,
        request(chat.session.id, CommandId::new()),
        true,
    ))
    .await
    .unwrap();
    let prepared = bounded(prepare_external_export(
        &mut client,
        &resolved,
        request(chat.session.id, CommandId::new()),
        false,
    ))
    .await
    .unwrap();
    assert_eq!(prepared.fit, dry.fit);
    assert_eq!(prepared.fit.budget_tokens, 106_400);
    assert!(prepared.items + ITEM_RESERVE <= 4_000);
    let written = bounded(write_external_export(&mut client, &resolved, &prepared))
        .await
        .unwrap();
    // 14:00 UTC is 09:00 five hours west.
    assert_eq!(
        written.path,
        fixture.root.join(format!(
            "codex/sessions/2026/12/09/rollout-2026-12-09T09-00-00-{}.jsonl",
            prepared.external_session_id
        ))
    );
    assert_eq!(mode(&written.path), 0o600);
    assert_eq!(mode(&fixture.root.join("codex/sessions/2026/12/09")), 0o700);
    let bytes = fs::read(&written.path).unwrap();
    assert!(!contains(&bytes, SENTINEL));
    assert!(contains(
        &bytes,
        "Continued from Quip: Export check <redacted:ANTHROPIC_API_KEY>"
    ));
    let rollout = codex_read::read(&bytes, &Default::default()).unwrap();
    assert_eq!(rollout.meta.model_provider.as_deref(), Some("lb"));
    assert_eq!(
        rollout.meta.thread_id.as_deref(),
        Some(prepared.external_session_id.as_str())
    );
    assert_eq!(rollout.meta.cwd.as_deref(), fixture.work.to_str());
    assert!(!rollout.items.is_empty());
    assert_eq!(
        resume_command(&resolved, &prepared, Some(&written)),
        ["codex", "resume", prepared.external_session_id.as_str()]
    );
    let report = export_report(chat.session.id, &resolved, &prepared, Some(&written));
    assert_eq!(report["provider"]["id"], "lb");
    assert_eq!(report["provider"]["recent_threads_agree"], false);

    // Only configured ids can be chosen, and choosing one does not warn.
    let error = fixture
        .resolve_with(&fixture.env(), ExternalAgent::Codex, Some("other"))
        .unwrap_err();
    assert!(error.is_refused(), "{error}");
    let chosen = fixture
        .resolve_with(&fixture.env(), ExternalAgent::Codex, Some("openai"))
        .unwrap();
    assert_eq!(chosen.provider.as_ref().unwrap().choice.id, "openai");
    assert!(chosen.warnings.is_empty());
    let others: Vec<_> = runs
        .iter()
        .chain(fixture.invocations().iter())
        .filter(|run| !matches!(run.2.as_str(), "--version" | "debug models --bundled"))
        .cloned()
        .collect();
    assert!(others.is_empty(), "{others:?}");
    drop(client);
    daemon.stop().await;
}

/// An unnamed chat with `payloads` as its history.
async fn unnamed_chat(
    fixture: &Fixture,
    client: &mut Client,
    payloads: Vec<NodePayload>,
) -> SessionId {
    let environment =
        fixture.environment(&[("ANTHROPIC_API_KEY", SENTINEL), ("PATH", "/usr/bin:/bin")]);
    let CommandResult::Session(session) = execute(
        client,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: fixture.work.to_str().unwrap().into(),
            name: String::new(),
            environment: Some(environment),
            tools: None,
        },
    )
    .await
    else {
        panic!("expected a session");
    };
    for payload in payloads {
        append(client, session.id, payload, None).await;
    }
    session.id
}

#[tokio::test]
async fn an_unnamed_chat_is_exported_under_its_first_request() {
    let fixture = Fixture::new();
    codex_config(
        &fixture,
        "model_provider = \"lb\"\n[model_providers.lb]\nname = \"Local\"\n",
    );
    let (daemon, mut client) = fixture.start().await;
    let claude = fixture.resolve(ExternalAgent::ClaudeCode);
    let codex = fixture.resolve(ExternalAgent::Codex);
    let first = format!("Deploy with\nkey {SENTINEL}");
    let label = "Deploy with key <redacted:ANTHROPIC_API_KEY>";
    let cases = [
        (
            vec![
                text(Role::User, &first),
                text(Role::Assistant, "Deployed."),
                text(Role::User, "Now roll it back."),
                text(Role::Assistant, "Rolled back."),
            ],
            label,
        ),
        // Nothing to go by: a reply without a request.
        (
            vec![text(Role::Assistant, "Ready when you are.")],
            "Untitled chat",
        ),
    ];
    for (payloads, expected) in cases {
        let id = unnamed_chat(&fixture, &mut client, payloads).await;
        let prepared = bounded(prepare_external_export(
            &mut client,
            &claude,
            request(id, CommandId::new()),
            false,
        ))
        .await
        .unwrap();
        let written = bounded(write_external_export(&mut client, &claude, &prepared))
            .await
            .unwrap();
        let bytes = fs::read(&written.path).unwrap();
        assert!(!contains(&bytes, SENTINEL));
        let transcript = claude_read::read(&bytes, &Default::default()).unwrap();
        assert_eq!(
            transcript.title.as_deref(),
            Some(format!("Quip: {expected}").as_str())
        );
        assert!(
            contains(&bytes, &format!("continues Quip chat \\\"{expected}\\\" (")),
            "{}",
            String::from_utf8_lossy(&bytes)
        );

        let prepared = bounded(prepare_external_export(
            &mut client,
            &codex,
            request(id, CommandId::new()),
            false,
        ))
        .await
        .unwrap();
        let written = bounded(write_external_export(&mut client, &codex, &prepared))
            .await
            .unwrap();
        let bytes = fs::read(&written.path).unwrap();
        assert!(!contains(&bytes, SENTINEL));
        assert!(
            contains(&bytes, &format!("Continued from Quip: {expected}\\n")),
            "{}",
            String::from_utf8_lossy(&bytes)
        );
    }
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn unusable_codex_and_missing_stores_are_refused_before_rendering() {
    let fixture = Fixture::new();
    codex_config(&fixture, "model_provider = \"ghost\"\n");
    let error = fixture
        .resolve_with(&fixture.env(), ExternalAgent::Codex, None)
        .unwrap_err();
    assert!(error.is_refused(), "{error}");
    assert!(error.to_string().contains("\"ghost\""), "{error}");

    codex_config(
        &fixture,
        "profile = \"work\"\nmodel_provider = \"openai\"\n",
    );
    let error = fixture
        .resolve_with(&fixture.env(), ExternalAgent::Codex, None)
        .unwrap_err();
    assert!(error.is_refused(), "{error}");
    assert!(error.to_string().contains("profile"), "{error}");
    assert!(error.to_string().contains("Export again"), "{error}");

    let missing = fixture.root.join("missing");
    let env = fixture
        .env()
        .with("CODEX_HOME", &missing)
        .with("CLAUDE_CONFIG_DIR", &missing);
    for agent in [ExternalAgent::Codex, ExternalAgent::ClaudeCode] {
        let error = fixture.resolve_with(&env, agent, None).unwrap_err();
        assert!(error.is_not_found(), "{error}");
    }
    assert!(
        fixture
            .invocations()
            .iter()
            .all(|run| run.2 == "--version" || run.2 == "debug models --bundled")
    );
}

#[tokio::test]
async fn small_targets_ephemeral_chats_and_empty_chats_are_refused() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = chat(&fixture, &mut client).await;
    let small = fixture
        .resolve_with(
            &fixture
                .env()
                .with("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "85000"),
            ExternalAgent::ClaudeCode,
            None,
        )
        .unwrap();
    let error = bounded(prepare_external_export(
        &mut client,
        &small,
        request(chat.session.id, CommandId::new()),
        true,
    ))
    .await
    .unwrap_err();
    assert!(error.is_refused(), "{error}");
    assert!(error.to_string().contains("too small"), "{error}");

    let resolved = fixture.resolve(ExternalAgent::ClaudeCode);
    let action =
        EnvironmentStore::create_session(&fixture.paths.state, &fixture.work, true).unwrap();
    let ServerResult::Command(outcome) = bounded(client.request(action)).await.unwrap() else {
        panic!("expected an ephemeral chat");
    };
    let CommandResult::Session(ephemeral) = outcome.result else {
        panic!("expected a session");
    };
    let mut other = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let error = bounded(prepare_external_export(
        &mut other,
        &resolved,
        request(ephemeral.id, CommandId::new()),
        false,
    ))
    .await
    .unwrap_err();
    assert!(error.is_refused(), "{error}");
    assert!(error.to_string().contains("Ephemeral"), "{error}");

    let CommandResult::Session(empty) = execute(
        &mut other,
        Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: fixture.work.to_str().unwrap().into(),
            name: "Empty".into(),
            environment: None,
            tools: None,
        },
    )
    .await
    else {
        panic!("expected a session");
    };
    let error = bounded(prepare_external_export(
        &mut other,
        &resolved,
        request(empty.id, CommandId::new()),
        false,
    ))
    .await
    .unwrap_err();
    assert!(error.is_refused(), "{error}");
    let error = bounded(prepare_external_export(
        &mut other,
        &resolved,
        request(SessionId::new(), CommandId::new()),
        false,
    ))
    .await
    .unwrap_err();
    assert!(error.is_not_found(), "{error}");
    assert_eq!(fixture.staged(), 0);
    assert!(!fixture.root.join("claude/projects").exists());
    drop(client);
    drop(other);
    daemon.stop().await;
}

#[tokio::test]
async fn a_running_step_is_left_out_and_a_node_bounds_the_export() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start().await;
    let chat = chat(&fixture, &mut client).await;
    let id = chat.session.id;
    append(&mut client, id, text(Role::User, "Run it once more."), None).await;
    let CommandResult::Run(run) = execute(
        &mut client,
        Command::BeginRun {
            id: RunId::new(),
            session_id: id,
            branch_id: chat.session.active_branch,
        },
    )
    .await
    else {
        panic!("expected a run");
    };
    append(
        &mut client,
        id,
        call("call_live_step", "printenv"),
        Some(run.lease()),
    )
    .await;
    let resolved = fixture.resolve(ExternalAgent::ClaudeCode);
    let prepared = bounded(prepare_external_export(
        &mut client,
        &resolved,
        request(id, CommandId::new()),
        false,
    ))
    .await
    .unwrap();
    assert!(prepared.in_flight_excluded);
    assert!(
        prepared
            .notices
            .iter()
            .any(|notice| notice.contains("running")),
        "{:?}",
        prepared.notices
    );
    let written = bounded(write_external_export(&mut client, &resolved, &prepared))
        .await
        .unwrap();
    let bytes = fs::read(&written.path).unwrap();
    assert!(!contains(&bytes, "call_live_step"));
    assert!(!contains(&bytes, "printenv"));
    assert!(contains(&bytes, "Run it once more."));

    // A node ends the export there.
    let mut through = request(id, CommandId::new());
    through.node = Some(chat.first_answer);
    let early = bounded(prepare_external_export(
        &mut client,
        &resolved,
        through,
        true,
    ))
    .await
    .unwrap();
    assert_eq!(early.head, chat.first_answer);
    assert_eq!(early.turns, 1);
    assert!(!early.in_flight_excluded);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn a_folder_with_a_long_slug_exports_where_claude_code_can_resume_it() {
    let fixture = Fixture::new();
    let long = fixture
        .work
        .join("a-folder-name-long-enough-to-matter".repeat(3))
        .join("and-another-level-of-nesting".repeat(3));
    fs::create_dir_all(&long).unwrap();
    let long = fs::canonicalize(long).unwrap();
    let slug = slug_for(long.to_str().unwrap());
    assert!(slug.len() > 200);
    let (daemon, mut client) = fixture.start().await;
    let chat = chat(&fixture, &mut client).await;
    let options = ExternalExportOptions {
        agent: ExternalAgent::ClaudeCode,
        model: None,
        codex_provider: None,
        utc_offset_seconds: 0,
    };
    let spawner = ProcessSpawner::new(fixture.root.join("tmp"));
    let resolve = || {
        resolve_export_target(&fixture.env(), &options, &long, &fixture.paths, &spawner).unwrap()
    };

    // Without a directory of Claude Code's own, Quip's directory is used and
    // the session is resumed by its path.
    let resolved = resolve();
    let own = fixture.paths.state.join("interchange/claude-sessions");
    assert_eq!(
        resolved.destination,
        Destination::Claude {
            dir: own.clone(),
            fallback: true
        }
    );
    let prepared = bounded(prepare_external_export(
        &mut client,
        &resolved,
        request(chat.session.id, CommandId::new()),
        false,
    ))
    .await
    .unwrap();
    let written = bounded(write_external_export(&mut client, &resolved, &prepared))
        .await
        .unwrap();
    assert!(written.path.starts_with(&own));
    assert_eq!(
        resume_command(&resolved, &prepared, Some(&written)),
        [
            "claude".to_owned(),
            "--resume".into(),
            written.path.display().to_string()
        ]
    );

    // A hashed directory that already holds a session recorded here is
    // this folder's.
    let hashed = fixture
        .root
        .join("claude/projects")
        .join(format!("{}-1a2b3c", &slug[..200]));
    fs::create_dir_all(&hashed).unwrap();
    let line = json!({
        "type": "user",
        "uuid": "00000000-0000-4000-8000-000000000001",
        "parentUuid": null,
        "sessionId": "5b0e8c1e-0000-4000-8000-000000000000",
        "cwd": long.to_str().unwrap(),
        "timestamp": "2026-12-01T10:00:00.000Z",
        "message": {"role": "user", "content": "Earlier work."},
    });
    fs::write(
        hashed.join("5b0e8c1e-0000-4000-8000-000000000000.jsonl"),
        format!("{line}\n"),
    )
    .unwrap();
    assert_eq!(
        resolve().destination,
        Destination::Claude {
            dir: hashed,
            fallback: false
        }
    );
    drop(client);
    daemon.stop().await;
}
