#![cfg(all(feature = "client", feature = "server"))]
//! Claude Code and Codex imports through a running daemon, with synthetic
//! stores in temporary directories.

use quip_external_session::claude::slug_for;
use quip_runtime::{
    Client, EnvironmentStore, RuntimeError, RuntimePaths,
    interchange_client::{
        EnvView, ExternalAgent, ForeignImportError, ForeignImportOptions, ForeignSource,
        ForeignUpload, commit_foreign_import, import_report, prepare_foreign_import,
        stage_foreign_import,
    },
    serve,
};
use quip_types::*;
use serde_json::{Value, json};
use sha2::Digest;
use std::{
    ffi::OsString,
    fs,
    future::Future,
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    sync::oneshot,
    task::JoinHandle,
    time::{sleep, timeout},
};

const SESSION: &str = "5b0e8c1e-0000-4000-8000-000000000000";
const THREAD: &str = "0199a0b1-7c2d-7e3f-8a4b-5c6d7e8f9a0b";
const SENTINEL: &str = "quip-import-sentinel-Zr8Qw2Lk5Np9Xv3T";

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
    directory: TempDir,
    paths: RuntimePaths,
    work: PathBuf,
    other: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .prefix("quip-foreign-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        for name in [
            "state", "config", "work", "other", "home", "claude", "codex",
        ] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(root.join(name))
                .unwrap();
        }
        let paths = RuntimePaths::new(root.join("state"), root.join("config")).unwrap();
        Self {
            directory,
            paths,
            work: root.join("work"),
            other: root.join("other"),
        }
    }

    fn root(&self) -> PathBuf {
        fs::canonicalize(self.directory.path()).unwrap()
    }

    fn env(&self) -> EnvView {
        let root = self.root();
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
        ])
    }

    /// Writes a Claude session under the slug of `stored_for`.
    fn claude_session(&self, stored_for: &Path, lines: &[u8]) -> PathBuf {
        let directory = self
            .root()
            .join("claude/projects")
            .join(slug_for(stored_for.to_str().unwrap()));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!("{SESSION}.jsonl"));
        fs::write(&path, lines).unwrap();
        path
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

    fn prepare(&self, options: &ForeignImportOptions) -> Result<ForeignUpload, ForeignImportError> {
        prepare_foreign_import(&self.env(), options, &self.work)
    }

    async fn import(
        &self,
        client: &mut Client,
        options: &ForeignImportOptions,
        environment: EnvironmentId,
    ) -> (ForeignUpload, ForeignImportPreview, ForeignImportReceipt) {
        let upload = self.prepare(options).unwrap();
        let preview = bounded(stage_foreign_import(client, &upload, Some(environment)))
            .await
            .unwrap();
        let receipt = bounded(commit_foreign_import(client, &preview, Some(environment)))
            .await
            .unwrap();
        (upload, preview, receipt)
    }
}

fn options(agent: ExternalAgent, source: ForeignSource) -> ForeignImportOptions {
    ForeignImportOptions {
        agent,
        source,
        cwd: None,
        use_recorded_cwd: false,
        fit: FitMode::Auto,
        policy: FitPolicy::default(),
    }
}

fn claude(cwd: &str, messages: &[Value]) -> Vec<u8> {
    let mut out = String::new();
    for (index, message) in messages.iter().enumerate() {
        let line = json!({
            "type": message["role"],
            "uuid": format!("00000000-0000-4000-8000-{:012}", index + 1),
            "parentUuid": (index > 0).then(|| format!("00000000-0000-4000-8000-{index:012}")),
            "sessionId": SESSION,
            "cwd": cwd,
            "timestamp": format!("2026-12-01T10:{:02}:00.000Z", index % 60),
            "message": message,
        });
        out.push_str(&line.to_string());
        out.push('\n');
    }
    out.into_bytes()
}

fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}

fn answer(text: &str) -> Value {
    json!({"role": "assistant", "id": format!("msg_{}", text.len()), "model": "claude-test",
        "content": [{"type": "text", "text": text}]})
}

fn call(id: &str, command: &str) -> Value {
    json!({"role": "assistant", "id": format!("msg_{id}"), "model": "claude-test",
        "content": [{"type": "tool_use", "id": id, "name": "Bash", "input": {"command": command}}]})
}

fn result(id: &str, text: &str) -> Value {
    json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "content": text}]})
}

fn conversation() -> Vec<Value> {
    vec![
        user("List the files."),
        call("toolu_01", "ls"),
        result("toolu_01", "a.txt\nb.txt"),
        answer("There are two files."),
    ]
}

async fn history(client: &mut Client, session: &Session) -> String {
    let ServerResult::Nodes(nodes) = bounded(client.request(ClientAction::ReadBranch {
        branch_id: session.active_branch,
        before: None,
        limit: 1_000,
        compact: false,
    }))
    .await
    .unwrap() else {
        panic!("expected nodes");
    };
    serde_json::to_string(&nodes).unwrap()
}

#[tokio::test]
async fn a_claude_session_imports_once_and_a_grown_one_makes_a_new_chat() {
    let fixture = Fixture::new();
    let work = fixture.work.to_str().unwrap().to_owned();
    let mut messages = conversation();
    fixture.claude_session(&fixture.work, &claude(&work, &messages));
    let (daemon, mut client) = fixture.start().await;
    let environment = fixture.environment(&[("PATH", "/usr/bin")]);
    let by_id = options(
        ExternalAgent::ClaudeCode,
        ForeignSource::SessionId(SESSION.into()),
    );
    let (upload, preview, receipt) = fixture.import(&mut client, &by_id, environment).await;
    assert_eq!(upload.cwd_source, CwdSource::RecordedMatch);
    assert!(receipt.applied);
    assert_eq!(receipt.session.cwd, work);
    assert_eq!(receipt.session.environment, Some(environment));
    assert!(
        history(&mut client, &receipt.session)
            .await
            .contains("There are two files.")
    );

    let report = import_report(&upload, &preview, Some(&receipt));
    assert_eq!(report["type"], "import_result");
    assert_eq!(report["applied"], true);
    assert_eq!(report["chat_id"], receipt.session.id.to_string());
    assert_eq!(report["source"]["agent"], "claude_code");
    assert_eq!(report["source"]["session_id"], SESSION);
    assert_eq!(report["source"]["status"], "new");
    assert_eq!(report["cwd"]["source"], "recorded_match");
    assert_eq!(report["cwd"]["folder_trusted"], false);
    assert_eq!(
        report["resume"],
        json!(["quip", "--session", receipt.session.id.to_string()])
    );
    assert!(report.get("dry_run").is_none());

    // The same bytes again, found as the newest session in this folder.
    let latest = options(ExternalAgent::ClaudeCode, ForeignSource::Latest);
    let (_, again, repeat) = fixture.import(&mut client, &latest, environment).await;
    assert_eq!(
        again.status,
        ReimportStatus::Unchanged {
            session: receipt.session.id
        }
    );
    assert!(!repeat.applied);
    assert_eq!(repeat.session.id, receipt.session.id);

    // A grown session is a new chat that names the earlier one.
    messages.push(user("And now?"));
    messages.push(answer("Done."));
    fixture.claude_session(&fixture.work, &claude(&work, &messages));
    let (_, grown, second) = fixture.import(&mut client, &by_id, environment).await;
    assert_eq!(
        grown.status,
        ReimportStatus::EarlierImportExists {
            session: receipt.session.id
        }
    );
    assert!(second.applied);
    assert_ne!(second.session.id, receipt.session.id);
    assert!(
        grown
            .notices
            .iter()
            .any(|notice| notice.contains(&receipt.session.id.to_string()))
    );
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn a_store_reached_through_a_link_names_the_same_source() {
    let fixture = Fixture::new();
    let work = fixture.work.to_str().unwrap().to_owned();
    let path = fixture.claude_session(&fixture.work, &claude(&work, &conversation()));
    let link = fixture.root().join("claude-link");
    std::os::unix::fs::symlink(fixture.root().join("claude"), &link).unwrap();
    let env = EnvView::from_vars([
        (
            OsString::from("HOME"),
            fixture.root().join("home").into_os_string(),
        ),
        (OsString::from("CLAUDE_CONFIG_DIR"), link.into_os_string()),
    ]);
    let (daemon, mut client) = fixture.start().await;
    let environment = fixture.environment(&[("PATH", "/usr/bin")]);
    let by_id = options(
        ExternalAgent::ClaudeCode,
        ForeignSource::SessionId(SESSION.into()),
    );
    let upload = prepare_foreign_import(&env, &by_id, &fixture.work).unwrap();
    assert_eq!(upload.path, path, "the located file is canonical");
    let preview = bounded(stage_foreign_import(
        &mut client,
        &upload,
        Some(environment),
    ))
    .await
    .unwrap();
    let receipt = bounded(commit_foreign_import(
        &mut client,
        &preview,
        Some(environment),
    ))
    .await
    .unwrap();
    assert!(receipt.applied);

    // The same file by its real path is the same source.
    let (_, again, repeat) = fixture
        .import(
            &mut client,
            &options(ExternalAgent::ClaudeCode, ForeignSource::Path(path)),
            environment,
        )
        .await;
    assert_eq!(
        again.status,
        ReimportStatus::Unchanged {
            session: receipt.session.id
        }
    );
    assert!(!repeat.applied);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn the_folder_follows_the_flag_the_recording_or_this_folder() {
    let fixture = Fixture::new();
    let other = fixture.other.to_str().unwrap().to_owned();
    let work = fixture.work.to_str().unwrap().to_owned();
    let (daemon, mut client) = fixture.start().await;
    let environment = fixture.environment(&[]);

    // Recorded elsewhere, imported here: this folder, with a notice.
    let path = fixture.claude_session(&fixture.other, &claude(&other, &conversation()));
    let by_path = options(ExternalAgent::ClaudeCode, ForeignSource::Path(path.clone()));
    let (upload, preview, receipt) = fixture.import(&mut client, &by_path, environment).await;
    assert_eq!(upload.cwd_source, CwdSource::Client);
    assert_eq!(receipt.session.cwd, work);
    assert!(
        preview
            .notices
            .iter()
            .any(|notice| notice.contains("--use-recorded-cwd")),
        "{:?}",
        preview.notices
    );

    // --cwd wins.
    let mut flagged = by_path.clone();
    flagged.cwd = Some(fixture.other.clone());
    let upload = fixture.prepare(&flagged).unwrap();
    assert_eq!(
        (upload.cwd.as_str(), upload.cwd_source),
        (other.as_str(), CwdSource::Flag)
    );

    // --use-recorded-cwd uses the recorded folder when the transcript is
    // stored under its slug.
    let mut recorded = by_path.clone();
    recorded.use_recorded_cwd = true;
    let upload = fixture.prepare(&recorded).unwrap();
    assert_eq!(
        (upload.cwd.as_str(), upload.cwd_source),
        (other.as_str(), CwdSource::RecordedExplicit)
    );
    // These bytes are already a chat, which keeps the folder it runs in.
    let preview = bounded(stage_foreign_import(&mut client, &upload, None))
        .await
        .unwrap();
    assert_eq!(
        preview.status,
        ReimportStatus::Unchanged {
            session: receipt.session.id
        }
    );
    assert_eq!(
        (preview.cwd.as_str(), preview.cwd_source),
        (work.as_str(), CwdSource::Client)
    );
    assert!(
        preview
            .notices
            .iter()
            .any(|notice| notice.contains(&format!("runs in {work}, not in {other}"))),
        "{:?}",
        preview.notices
    );
    let report = import_report(&upload, &preview, None);
    assert_eq!(report["cwd"]["path"], work.as_str());

    // ... and refuses when it is stored under another folder's slug.
    let mismatched = fixture.claude_session(&fixture.work, &claude(&other, &conversation()));
    let mut wrong = recorded.clone();
    wrong.source = ForeignSource::Path(mismatched);
    let error = fixture.prepare(&wrong).unwrap_err();
    assert!(error.is_refused(), "{error}");
    assert_eq!(
        error.to_string(),
        "the recorded folder does not match where the transcript is stored"
    );

    // A recorded folder that does not exist here is refused, never created.
    let gone = fixture.root().join("gone");
    let missing = fixture.claude_session(&gone, &claude(gone.to_str().unwrap(), &conversation()));
    let mut absent = recorded.clone();
    absent.source = ForeignSource::Path(missing);
    let error = fixture.prepare(&absent).unwrap_err();
    assert!(error.is_refused(), "{error}");
    assert!(!gone.exists());
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn sidecars_come_only_from_the_sessions_own_layout() {
    let fixture = Fixture::new();
    let work = fixture.work.to_str().unwrap().to_owned();
    let secret = fixture.root().join("secret.txt");
    fs::write(&secret, format!("outside the layout {SENTINEL}")).unwrap();
    let messages = vec![
        user("Run them."),
        call("toolu_ok", "seq 1 100000"),
        result(
            "toolu_ok",
            &format!(
                "Output too large. Full output saved to: {}/{SESSION}/tool-results/toolu_ok.txt",
                fixture.root().display()
            ),
        ),
        call("toolu_link", "cat secret"),
        result(
            "toolu_link",
            "Full output saved to: tool-results/toolu_link.txt",
        ),
        call("toolu_up", "cat"),
        result(
            "toolu_up",
            "Full output saved to: tool-results/../../secret.txt",
        ),
        call("toolu_abs", "cat"),
        result(
            "toolu_abs",
            &format!("Full output saved to: {}", secret.display()),
        ),
        call("../../secret", "cat"),
        result("../../secret", "nothing"),
        answer("Done."),
    ];
    let path = fixture.claude_session(&fixture.work, &claude(&work, &messages));
    let results = path.parent().unwrap().join(SESSION).join("tool-results");
    fs::create_dir_all(&results).unwrap();
    fs::write(results.join("toolu_ok.txt"), "1\n2\n3\nfull sidecar text\n").unwrap();
    std::os::unix::fs::symlink(&secret, results.join("toolu_link.txt")).unwrap();
    let (daemon, mut client) = fixture.start().await;
    let environment = fixture.environment(&[]);
    let by_path = options(ExternalAgent::ClaudeCode, ForeignSource::Path(path));
    let (upload, preview, receipt) = fixture.import(&mut client, &by_path, environment).await;
    assert_eq!(upload.sidecars, 1);
    assert_eq!(upload.skipped_sidecars, 1);
    assert!(preview.findings.lossy >= 1);
    let report = import_report(&upload, &preview, Some(&receipt));
    assert!(
        report["notices"]
            .to_string()
            .contains("1 saved tool outputs were not read")
    );
    let text = history(&mut client, &receipt.session).await;
    assert!(
        !text.contains(SENTINEL),
        "a file outside the layout was read"
    );
    let digest: String = sha2::Sha256::digest(b"1\n2\n3\nfull sidecar text\n")
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert!(text.contains(&digest), "the sidecar is attached as a blob");
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn the_new_chats_credentials_never_reach_the_journal() {
    let fixture = Fixture::new();
    let work = fixture.work.to_str().unwrap().to_owned();
    let messages = vec![
        user("Print the token."),
        call("toolu_01", "printenv DEPLOY_TOKEN"),
        result("toolu_01", &format!("{SENTINEL}\nok")),
        answer("Printed."),
    ];
    let path = fixture.claude_session(&fixture.work, &claude(&work, &messages));
    let (daemon, mut client) = fixture.start().await;
    let environment = fixture.environment(&[("DEPLOY_TOKEN", SENTINEL)]);
    let (_, preview, receipt) = fixture
        .import(
            &mut client,
            &options(ExternalAgent::ClaudeCode, ForeignSource::Path(path)),
            environment,
        )
        .await;
    assert!(preview.redactions >= 1);
    let text = history(&mut client, &receipt.session).await;
    assert!(!text.contains(SENTINEL));
    assert!(text.contains("ok"));
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn codex_rollouts_import_plain_or_compressed() {
    let fixture = Fixture::new();
    let work = fixture.work.to_str().unwrap().to_owned();
    let template = fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/interchange/codex/aborted.input.jsonl"),
    )
    .unwrap();
    let rollout = String::from_utf8(template)
        .unwrap()
        .replace("\"/work/demo\"", &serde_json::to_string(&work).unwrap())
        .into_bytes();
    let day = fixture.root().join("codex/sessions/2026/12/02");
    fs::create_dir_all(&day).unwrap();
    let compressed = ruzstd::encoding::compress_to_vec(
        &rollout[..],
        ruzstd::encoding::CompressionLevel::Fastest,
    );
    fs::write(
        day.join(format!("rollout-2026-12-02T09-00-00-{THREAD}.jsonl.zst")),
        &compressed,
    )
    .unwrap();
    let plain = fixture
        .other
        .join(format!("rollout-2026-12-02T09-00-00-{THREAD}.jsonl"));
    fs::write(&plain, &rollout).unwrap();

    let (daemon, mut client) = fixture.start().await;
    let environment = fixture.environment(&[]);
    // A compressed rollout's folder is known only after the daemon reads it.
    let mut by_id = options(
        ExternalAgent::Codex,
        ForeignSource::SessionId(THREAD.into()),
    );
    by_id.use_recorded_cwd = true;
    let upload = fixture.prepare(&by_id).unwrap();
    assert_eq!(upload.recorded_cwd, None);
    let preview = bounded(stage_foreign_import(
        &mut client,
        &upload,
        Some(environment),
    ))
    .await
    .unwrap();
    assert_eq!(preview.cwd_source, CwdSource::RecordedExplicit);
    assert_eq!(preview.recorded_cwd.as_deref(), Some(work.as_str()));
    let receipt = bounded(commit_foreign_import(
        &mut client,
        &preview,
        Some(environment),
    ))
    .await
    .unwrap();
    assert!(receipt.applied);
    assert_eq!(receipt.agent, ExternalAgent::Codex);

    let (upload, plain_preview, plain_receipt) = fixture
        .import(
            &mut client,
            &options(ExternalAgent::Codex, ForeignSource::Path(plain)),
            environment,
        )
        .await;
    assert_eq!(upload.cwd_source, CwdSource::RecordedMatch);
    assert_eq!(plain_preview.entries, preview.entries);
    // A different file is a different source, so it is a new chat.
    assert_ne!(plain_receipt.session.id, receipt.session.id);

    // A name with a control character is recorded with it replaced.
    let odd = fixture.other.join("rollout\ncopy.jsonl");
    fs::write(&odd, &rollout).unwrap();
    let upload = fixture
        .prepare(&options(ExternalAgent::Codex, ForeignSource::Path(odd)))
        .unwrap();
    let dry = bounded(stage_foreign_import(&mut client, &upload, None))
        .await
        .unwrap();
    assert_eq!(dry.source_file, "rollout\u{fffd}copy.jsonl");
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn missing_and_oversized_sources_are_refused_before_upload() {
    let fixture = Fixture::new();
    let work = fixture.work.to_str().unwrap().to_owned();
    fixture.claude_session(&fixture.work, &claude(&work, &conversation()));

    let error = fixture
        .prepare(&options(
            ExternalAgent::ClaudeCode,
            ForeignSource::SessionId("6c1f9d2e-0000-4000-8000-000000000000".into()),
        ))
        .unwrap_err();
    assert!(error.is_not_found(), "{error}");
    let error = fixture
        .prepare(&options(
            ExternalAgent::ClaudeCode,
            ForeignSource::Path(fixture.root().join("missing.jsonl")),
        ))
        .unwrap_err();
    assert!(error.is_not_found(), "{error}");
    let error = fixture
        .prepare(&options(ExternalAgent::Codex, ForeignSource::Latest))
        .unwrap_err();
    assert!(error.is_not_found(), "{error}");
    fs::remove_dir(fixture.root().join("codex")).unwrap();
    let error = fixture
        .prepare(&options(ExternalAgent::Codex, ForeignSource::Latest))
        .unwrap_err();
    assert!(error.is_not_found(), "{error}");

    // Over 256 MiB, without reading it.
    let huge = fixture.other.join(format!("{SESSION}.jsonl"));
    fs::File::create(&huge)
        .unwrap()
        .set_len(256 * 1024 * 1024 + 1)
        .unwrap();
    let error = fixture
        .prepare(&options(
            ExternalAgent::ClaudeCode,
            ForeignSource::Path(huge),
        ))
        .unwrap_err();
    assert!(error.is_refused(), "{error}");
    assert!(error.to_string().contains("256 MiB"));

    // More than a million lines.
    let lines = fixture.work.join(format!("{SESSION}.jsonl"));
    fs::write(&lines, "{}\n".repeat(1_000_001)).unwrap();
    let error = fixture
        .prepare(&options(
            ExternalAgent::ClaudeCode,
            ForeignSource::Path(lines),
        ))
        .unwrap_err();
    assert!(error.is_refused(), "{error}");
    assert!(error.to_string().contains("1000000 lines"));

    // A file whose name is not a session's.
    let odd = fixture.work.join("notes.txt");
    fs::write(&odd, "{}\n").unwrap();
    let error = fixture
        .prepare(&options(ExternalAgent::Codex, ForeignSource::Path(odd)))
        .unwrap_err();
    assert!(error.is_refused(), "{error}");
}

#[tokio::test]
async fn a_dry_run_reports_without_creating_and_a_declined_snapshot_is_discarded() {
    let fixture = Fixture::new();
    let work = fixture.work.to_str().unwrap().to_owned();
    let path = fixture.claude_session(&fixture.work, &claude(&work, &conversation()));
    let (daemon, mut client) = fixture.start().await;
    let upload = fixture
        .prepare(&options(
            ExternalAgent::ClaudeCode,
            ForeignSource::Path(path),
        ))
        .unwrap();
    let preview = bounded(stage_foreign_import(&mut client, &upload, None))
        .await
        .unwrap();
    let report = import_report(&upload, &preview, None);
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["applied"], false);
    assert_eq!(report["chat_id"], Value::Null);
    assert_eq!(report["resume"], Value::Null);
    assert!(report["notices"].to_string().contains("token-shaped"));
    quip_runtime::interchange_client::close_foreign_import(&mut client)
        .await
        .unwrap();
    let ServerResult::Sessions(sessions) =
        bounded(client.request(ClientAction::ListSessions { limit: 10 }))
            .await
            .unwrap()
    else {
        panic!("expected sessions");
    };
    assert!(sessions.is_empty());

    let environment = fixture.environment(&[("PATH", "/usr/bin")]);
    let snapshot = fixture
        .paths
        .state
        .join("environments")
        .join(format!("{environment}.json"));
    assert!(snapshot.exists());
    quip_runtime::interchange_client::discard_import_environment(&fixture.paths, environment)
        .unwrap();
    assert!(!snapshot.exists());
    drop(client);
    daemon.stop().await;
}
