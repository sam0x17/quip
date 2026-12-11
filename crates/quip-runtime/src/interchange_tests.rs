use super::*;
use crate::{ephemeral::EphemeralChats, journal::JournalHandle, transfer::Transfer};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use quip_external_session::bundle::{BundleHeader, Sidecar, Transcript, TranscriptSource};
use quip_store::Store;
use serde_json::{Value, json};
use std::{borrow::Cow, ffi::OsString, path::PathBuf};
use tokio::sync::mpsc;

const CLAUDE_SESSION: &str = "5b0e8c1e-0000-4000-8000-000000000000";
const CODEX_THREAD: &str = "0199a0b1-7c2d-7e3f-8a4b-5c6d7e8f9a0b";
const WORK: &str = "/work/demo";
const SENTINEL: &str = "quip-sentinel-7Hq2LmX9vR4tB8nK3pW6";

struct Fixture {
    _directory: tempfile::TempDir,
    state: PathBuf,
    services: TransferServices,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let state = std::fs::canonicalize(directory.path())
            .unwrap()
            .join("state");
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(&state)
            .unwrap();
        let database = state.join("journal.sqlite3");
        let (sender, mut receiver) = mpsc::channel::<crate::journal::Job>(16);
        let path = database.clone();
        std::thread::spawn(move || {
            let mut store = Store::open(path).unwrap();
            while let Some(job) = receiver.blocking_recv() {
                job(&mut store);
            }
        });
        let services = TransferServices {
            database,
            state: state.clone(),
            staging: crate::transfer::prepare_staging(&state).unwrap(),
            journal: JournalHandle::new(sender),
            blobs: Arc::new(BlobStore::open(state.join("blobs")).unwrap()),
            ephemeral: EphemeralChats::default(),
            permits: Arc::new(tokio::sync::Semaphore::new(2)),
            foreign: ForeignServices::new(None, Some(EnvironmentStore::open(&state).unwrap())),
        };
        Self {
            _directory: directory,
            state,
            services,
        }
    }

    fn conversions(&self) -> u64 {
        self.services.foreign.conversions.load(Ordering::Relaxed)
    }

    fn environment(&self, variables: &[(&str, &str)]) -> EnvironmentId {
        EnvironmentStore::open(&self.state)
            .unwrap()
            .save(
                variables
                    .iter()
                    .map(|(name, value)| (OsString::from(name), OsString::from(value))),
            )
            .unwrap()
    }

    async fn call<T: Send + 'static>(
        &self,
        action: impl FnOnce(&mut Store) -> quip_store::Result<T> + Send + 'static,
    ) -> T {
        self.services.journal.call(action).await.unwrap()
    }

    async fn upload(&self, transfer: &mut Transfer, bytes: &[u8]) {
        let action = SessionTransferAction::BeginImport {
            length: bytes.len() as u64,
        };
        transfer.handle(&self.services, action, None).await.unwrap();
        let mut offset = 0;
        for chunk in bytes.chunks(SESSION_TRANSFER_CHUNK_BYTES) {
            let action = SessionTransferAction::Write {
                offset,
                base64: STANDARD.encode(chunk),
            };
            transfer.handle(&self.services, action, None).await.unwrap();
            offset += chunk.len() as u64;
        }
    }

    async fn inspect(
        &self,
        transfer: &mut Transfer,
        inspect: ForeignInspect,
    ) -> Reply<ForeignImportPreview> {
        let action = SessionTransferAction::InspectForeign(Box::new(inspect));
        match transfer.handle(&self.services, action, None).await? {
            ServerResult::SessionTransfer(result) => match *result {
                SessionTransferResult::Inspected(preview) => Ok(*preview.foreign.unwrap()),
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn commit(
        &self,
        transfer: &mut Transfer,
        commit: ForeignImportCommit,
    ) -> Reply<ForeignImportReceipt> {
        let action = SessionTransferAction::CommitForeign(Box::new(commit));
        match transfer.handle(&self.services, action, None).await? {
            ServerResult::SessionTransfer(result) => match *result {
                SessionTransferResult::ImportedForeign(receipt) => Ok(*receipt),
                other => panic!("unexpected {other:?}"),
            },
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Uploads, inspects and commits with one environment, as the client
    /// does.
    async fn import(&self, bytes: &[u8]) -> (ForeignImportPreview, ForeignImportReceipt) {
        let environment = self.environment(&[("PATH", "/usr/bin")]);
        let mut transfer = Transfer::default();
        self.upload(&mut transfer, bytes).await;
        let preview = self
            .inspect(&mut transfer, inspect_at(WORK, Some(environment)))
            .await
            .unwrap();
        let receipt = self
            .commit(&mut transfer, commit_for(&preview, Some(environment)))
            .await
            .unwrap();
        (preview, receipt)
    }

    async fn history(&self, session: &Session) -> Vec<ConversationNode> {
        let branch = session.active_branch;
        let mut nodes = self
            .call(move |store| store.read_branch(branch, None, 1_000))
            .await;
        nodes.reverse();
        nodes
    }
}

fn inspect_at(cwd: &str, environment: Option<EnvironmentId>) -> ForeignInspect {
    ForeignInspect {
        cwd: cwd.into(),
        cwd_source: CwdSource::Flag,
        reported_recorded_cwd: None,
        environment,
        fit: FitMode::Auto,
        policy: FitPolicy::default(),
    }
}

fn commit_for(
    preview: &ForeignImportPreview,
    environment: Option<EnvironmentId>,
) -> ForeignImportCommit {
    ForeignImportCommit {
        command_id: CommandId::new(),
        prepared_key: preview.prepared_key.clone(),
        environment,
        cwd: preview.cwd.clone(),
        cwd_source: preview.cwd_source,
    }
}

fn claude_lines(messages: &[Value]) -> Vec<u8> {
    let mut out = String::new();
    for (index, message) in messages.iter().enumerate() {
        let uuid = format!("00000000-0000-4000-8000-{:012}", index + 1);
        let parent = (index > 0).then(|| format!("00000000-0000-4000-8000-{index:012}"));
        let line = json!({
            "type": message["role"],
            "uuid": uuid,
            "parentUuid": parent,
            "sessionId": CLAUDE_SESSION,
            "cwd": WORK,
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

fn reply(text: &str) -> Value {
    json!({"role": "assistant", "id": format!("msg_{}", text.len()), "model": "claude-test", "content": [{"type": "text", "text": text}]})
}

fn call(id: &str, command: &str) -> Value {
    json!({"role": "assistant", "id": format!("msg_{id}"), "model": "claude-test", "content": [{"type": "tool_use", "id": id, "name": "Bash", "input": {"command": command}}]})
}

fn result(id: &str, text: &str) -> Value {
    json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "content": text}]})
}

fn conversation() -> Vec<Value> {
    vec![
        user("List the files."),
        call("toolu_01", "ls"),
        result("toolu_01", "a.txt\nb.txt"),
        reply("There are two files."),
    ]
}

fn source(name: &str, consumed: usize) -> TranscriptSource {
    TranscriptSource {
        source_file: name.into(),
        source_path_sha256: lines::sha256_hex(name.as_bytes()),
        source_size: consumed as u64,
        consumed_bytes: consumed as u64,
        mtime_ms: 1_796_824_700_000,
    }
}

fn claude_bundle(transcript: &[u8], sidecars: &[(&str, &[u8])]) -> Vec<u8> {
    let header = BundleHeader {
        agent: BundleAgent::ClaudeCode,
        external_session_id: CLAUDE_SESSION.into(),
        created_by: "quip test".into(),
    };
    let transcript = Transcript {
        source: source(&format!("{CLAUDE_SESSION}.jsonl"), transcript.len()),
        encoding: Encoding::Identity,
        bytes: Cow::Borrowed(transcript),
    };
    let sidecars: Vec<Sidecar<'_>> = sidecars
        .iter()
        .map(|(id, bytes)| Sidecar {
            id: (*id).into(),
            bytes: Cow::Borrowed(*bytes),
        })
        .collect();
    bundle::encode(&header, &transcript, &sidecars)
        .unwrap()
        .to_vec()
}

fn codex_bundle(bytes: &[u8], encoding: Encoding) -> Vec<u8> {
    let header = BundleHeader {
        agent: BundleAgent::Codex,
        external_session_id: CODEX_THREAD.into(),
        created_by: "quip test".into(),
    };
    let name = match encoding {
        Encoding::Identity => format!("rollout-2026-12-02T09-00-00-{CODEX_THREAD}.jsonl"),
        Encoding::Zstd => format!("rollout-2026-12-02T09-00-00-{CODEX_THREAD}.jsonl.zst"),
    };
    let transcript = Transcript {
        source: source(&name, bytes.len()),
        encoding,
        bytes: Cow::Borrowed(bytes),
    };
    bundle::encode(&header, &transcript, &[]).unwrap().to_vec()
}

/// Reads a transcript from the repository's shared `fixtures/interchange`.
/// Returns `None` outside a Git checkout, such as in the crates.io package,
/// which does not include the shared fixtures; the caller then skips.
fn repository_fixture(path: &str) -> Option<Vec<u8>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    match std::fs::read(root.join("fixtures/interchange").join(path)) {
        Ok(bytes) => Some(bytes),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound && !root.join(".git").exists() =>
        {
            None
        }
        Err(error) => panic!("read fixtures/interchange/{path}: {error}"),
    }
}

fn node_text(nodes: &[ConversationNode]) -> String {
    nodes
        .iter()
        .map(|node| serde_json::to_string(&node.payload).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn a_commit_reuses_its_inspection_and_a_repeat_creates_nothing() {
    let fixture = Fixture::new();
    let bytes = claude_bundle(&claude_lines(&conversation()), &[]);
    let (preview, receipt) = fixture.import(&bytes).await;
    assert_eq!(fixture.conversions(), 1, "the commit reused the inspection");
    assert_eq!(preview.status, ReimportStatus::New);
    assert_eq!(preview.agent, ExternalAgent::ClaudeCode);
    assert_eq!(preview.recorded_cwd.as_deref(), Some(WORK));
    assert!(!preview.read_only);
    assert!(!preview.folder_trusted);
    assert!(receipt.applied);
    assert_eq!(receipt.session.cwd, WORK);
    let nodes = fixture.history(&receipt.session).await;
    assert_eq!(nodes.len() as u64, preview.entries);
    assert!(node_text(&nodes).contains("There are two files."));

    // The same bytes again: nothing is converted and the chat is returned.
    let mut transfer = Transfer::default();
    fixture.upload(&mut transfer, &bytes).await;
    let again = fixture
        .inspect(&mut transfer, inspect_at(WORK, None))
        .await
        .unwrap();
    assert_eq!(
        again.status,
        ReimportStatus::Unchanged {
            session: receipt.session.id
        }
    );
    assert_eq!(fixture.conversions(), 1);
    let repeat = fixture
        .commit(&mut transfer, commit_for(&again, None))
        .await
        .unwrap();
    assert!(!repeat.applied);
    assert_eq!(repeat.session.id, receipt.session.id);
    assert_eq!(repeat.revision, receipt.revision);
    let sessions = fixture.call(|store| store.list_sessions(10)).await;
    assert_eq!(sessions.len(), 1);

    // Asked for another folder, the preview shows the folder the existing
    // chat runs in and says the request does not apply.
    let mut transfer = Transfer::default();
    fixture.upload(&mut transfer, &bytes).await;
    let mut elsewhere = inspect_at("/sandbox/other", None);
    elsewhere.cwd_source = CwdSource::Client;
    let moved = fixture.inspect(&mut transfer, elsewhere).await.unwrap();
    assert_eq!(moved.cwd, WORK);
    assert_eq!(moved.cwd_source, CwdSource::Flag);
    assert!(
        moved
            .notices
            .iter()
            .any(|notice| notice.contains(&format!("runs in {WORK}, not in /sandbox/other"))),
        "{:?}",
        moved.notices
    );
    let opened = fixture
        .commit(&mut transfer, commit_for(&moved, None))
        .await
        .unwrap();
    assert_eq!(opened.session.id, receipt.session.id);
    assert_eq!(opened.session.cwd, WORK);
    assert_eq!(fixture.conversions(), 1, "nothing was converted again");
}

#[tokio::test]
async fn a_commit_whose_snapshot_disappeared_is_refused_before_it_stores_anything() {
    let fixture = Fixture::new();
    let bytes = claude_bundle(&claude_lines(&conversation()), &[]);
    let environment = fixture.environment(&[("PATH", "/usr/bin")]);
    let mut transfer = Transfer::default();
    fixture.upload(&mut transfer, &bytes).await;
    let preview = fixture
        .inspect(&mut transfer, inspect_at(WORK, Some(environment)))
        .await
        .unwrap();
    std::fs::remove_file(
        fixture
            .state
            .join("environments")
            .join(format!("{environment}.json")),
    )
    .unwrap();
    let error = fixture
        .commit(&mut transfer, commit_for(&preview, Some(environment)))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(
        error.message,
        "the captured environment snapshot disappeared or is not a private file of this user; capture the environment again and retry"
    );
    assert!(
        fixture
            .call(|store| store.list_sessions(10))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn a_lost_or_changed_conversion_is_converted_again() {
    let fixture = Fixture::new();
    let bytes = claude_bundle(&claude_lines(&conversation()), &[]);
    let environment = fixture.environment(&[]);
    let mut transfer = Transfer::default();
    fixture.upload(&mut transfer, &bytes).await;
    let preview = fixture
        .inspect(&mut transfer, inspect_at(WORK, Some(environment)))
        .await
        .unwrap();
    assert_eq!(fixture.conversions(), 1);
    // A restarted daemon has no cached conversion.
    transfer.forget_conversion();
    let receipt = fixture
        .commit(&mut transfer, commit_for(&preview, Some(environment)))
        .await
        .unwrap();
    assert_eq!(fixture.conversions(), 2);
    assert!(receipt.applied);

    // A commit that changes an input converts with the new one.
    let fixture = Fixture::new();
    let environment = fixture.environment(&[]);
    let mut transfer = Transfer::default();
    fixture.upload(&mut transfer, &bytes).await;
    let preview = fixture
        .inspect(&mut transfer, inspect_at(WORK, None))
        .await
        .unwrap();
    let mut commit = commit_for(&preview, Some(environment));
    commit.cwd = "/work/other".into();
    let receipt = fixture.commit(&mut transfer, commit).await.unwrap();
    assert_eq!(fixture.conversions(), 2);
    assert_eq!(receipt.session.cwd, "/work/other");

    // A commit needs an inspection on the same connection.
    let mut fresh = Transfer::default();
    fixture.upload(&mut fresh, &bytes).await;
    let error = fixture
        .commit(&mut fresh, commit_for(&preview, Some(environment)))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}

#[tokio::test]
async fn a_grown_source_creates_a_new_chat_with_a_notice() {
    let fixture = Fixture::new();
    let mut messages = conversation();
    let (_, first) = fixture
        .import(&claude_bundle(&claude_lines(&messages), &[]))
        .await;
    messages.push(user("And now?"));
    messages.push(reply("Done."));
    let (preview, second) = fixture
        .import(&claude_bundle(&claude_lines(&messages), &[]))
        .await;
    assert_eq!(
        preview.status,
        ReimportStatus::EarlierImportExists {
            session: first.session.id
        }
    );
    assert!(
        preview
            .notices
            .iter()
            .any(|notice| notice.contains(&first.session.id.to_string()))
    );
    assert!(second.applied);
    assert_ne!(second.session.id, first.session.id);
    // Each chat has its own ledger source until incremental re-import.
    assert_ne!(second.source_id, first.source_id);
    assert_eq!(second.revision, 1);
}

#[tokio::test]
async fn a_corrupted_upload_is_refused_whole() {
    let fixture = Fixture::new();
    let mut bytes = claude_bundle(&claude_lines(&conversation()), &[]);
    let at = bytes
        .windows(b"two files".len())
        .position(|window| window == b"two files")
        .unwrap();
    bytes[at] = b'T';
    let mut transfer = Transfer::default();
    fixture.upload(&mut transfer, &bytes).await;
    let error = fixture
        .inspect(&mut transfer, inspect_at(WORK, None))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(
        error.message,
        "The upload was corrupted; nothing was imported."
    );
    assert_eq!(fixture.conversions(), 0);

    // A bundle is never inspected or rendered as a Quip or version 3 session file.
    let bytes = claude_bundle(&claude_lines(&conversation()), &[]);
    fixture.upload(&mut transfer, &bytes).await;
    let error = transfer
        .handle(&fixture.services, SessionTransferAction::Inspect, None)
        .await
        .unwrap_err();
    assert!(
        error.message.contains("foreign import"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn a_compressed_rollout_is_decompressed_by_the_daemon() {
    let fixture = Fixture::new();
    let Some(plain) = repository_fixture("codex/aborted.input.jsonl") else {
        return;
    };
    // Two frames, the second ending in a partial line Codex was writing.
    let middle = plain.len() / 2;
    let mut tail = plain[middle..].to_vec();
    tail.extend_from_slice(b"{\"timestamp\":\"2026-12-02T09:59:00.000Z\",\"type\":\"respo");
    let mut compressed = ruzstd::encoding::compress_to_vec(
        &plain[..middle],
        ruzstd::encoding::CompressionLevel::Fastest,
    );
    compressed.extend(ruzstd::encoding::compress_to_vec(
        &tail[..],
        ruzstd::encoding::CompressionLevel::Fastest,
    ));
    let (compressed_preview, receipt) = fixture
        .import(&codex_bundle(&compressed, Encoding::Zstd))
        .await;
    assert!(receipt.applied);
    assert_eq!(compressed_preview.agent, ExternalAgent::Codex);
    assert_eq!(compressed_preview.recorded_cwd.as_deref(), Some(WORK));

    let other = Fixture::new();
    let (plain_preview, _) = other
        .import(&codex_bundle(&plain, Encoding::Identity))
        .await;
    assert_eq!(compressed_preview.entries, plain_preview.entries);
    assert_eq!(compressed_preview.turns, plain_preview.turns);

    // Garbage is refused, not imported.
    let mut transfer = Transfer::default();
    fixture
        .upload(&mut transfer, &codex_bundle(b"not zstd", Encoding::Zstd))
        .await;
    let error = fixture
        .inspect(&mut transfer, inspect_at(WORK, None))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(error.message.contains("zstd"), "{}", error.message);

    // The stored source is the sanitized, decompressed rollout.
    let revision = fixture
        .call(move |store| store.session_foreign_import(receipt.session.id))
        .await
        .unwrap();
    let mut stored = Vec::new();
    fixture
        .services
        .blobs
        .open_reader(&revision.stored)
        .unwrap()
        .read_to_end(&mut stored)
        .unwrap();
    assert_eq!(stored, sanitize::codex(&plain).into_owned());
}

#[tokio::test]
async fn the_reported_folder_is_checked_against_the_parsed_one() {
    let fixture = Fixture::new();
    let bytes = claude_bundle(&claude_lines(&conversation()), &[]);
    let mut transfer = Transfer::default();
    fixture.upload(&mut transfer, &bytes).await;
    let mut inspect = inspect_at(WORK, None);
    inspect.reported_recorded_cwd = Some("/work/elsewhere".into());
    let error = fixture.inspect(&mut transfer, inspect).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    assert_eq!(error.message, "The file changed during import; try again.");

    let mut inspect = inspect_at("/work/other", None);
    inspect.cwd_source = CwdSource::RecordedExplicit;
    let error = fixture.inspect(&mut transfer, inspect).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);

    let mut inspect = inspect_at(WORK, None);
    inspect.cwd_source = CwdSource::RecordedMatch;
    inspect.reported_recorded_cwd = Some(WORK.into());
    let preview = fixture.inspect(&mut transfer, inspect).await.unwrap();
    assert_eq!(preview.cwd_source, CwdSource::RecordedMatch);

    let error = fixture
        .inspect(&mut transfer, inspect_at("relative/path", None))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}

#[tokio::test]
async fn the_new_chats_credentials_are_redacted_from_imported_output() {
    let fixture = Fixture::new();
    let messages = vec![
        user("Show the config."),
        call("toolu_01", "cat .env"),
        result("toolu_01", &format!("SERVICE_TOKEN={SENTINEL}\nREGION=eu")),
        reply("The config sets a token."),
    ];
    let bytes = claude_bundle(&claude_lines(&messages), &[]);
    let environment = fixture.environment(&[("SERVICE_API_TOKEN", SENTINEL)]);
    let mut transfer = Transfer::default();
    fixture.upload(&mut transfer, &bytes).await;
    let preview = fixture
        .inspect(&mut transfer, inspect_at(WORK, Some(environment)))
        .await
        .unwrap();
    assert!(preview.redactions >= 1);
    assert!(!serde_json::to_string(&preview).unwrap().contains(SENTINEL));
    let receipt = fixture
        .commit(&mut transfer, commit_for(&preview, Some(environment)))
        .await
        .unwrap();
    assert_eq!(receipt.session.environment, Some(environment));
    let nodes = fixture.history(&receipt.session).await;
    let text = node_text(&nodes);
    assert!(text.contains("REGION=eu"));
    assert!(!text.contains(SENTINEL), "the journal holds the credential");
}

#[tokio::test]
async fn sidecars_attach_and_missing_ones_are_reported() {
    let fixture = Fixture::new();
    let saved = "Output too large. Full output saved to: /home/u/.claude/projects/-work-demo/5b0e8c1e-0000-4000-8000-000000000000/tool-results/toolu_01.txt";
    let missing = "Output too large. Full output saved to: /home/u/.claude/projects/-work-demo/5b0e8c1e-0000-4000-8000-000000000000/tool-results/toolu_02.txt";
    let messages = vec![
        user("Run both."),
        call("toolu_01", "seq 100000"),
        result("toolu_01", saved),
        call("toolu_02", "seq 200000"),
        result("toolu_02", missing),
        reply("Both ran."),
    ];
    let bytes = claude_bundle(&claude_lines(&messages), &[("toolu_01", b"1\n2\n3\n")]);
    let (preview, receipt) = fixture.import(&bytes).await;
    assert!(preview.findings.lossy >= 1);
    assert!(
        preview
            .notices
            .iter()
            .any(|notice| notice.starts_with("1 tool results"))
    );
    let revision = fixture
        .call(move |store| store.session_foreign_import(receipt.session.id))
        .await
        .unwrap();
    assert_eq!(revision.details.sidecars.len(), 1);
    let nodes = fixture.history(&receipt.session).await;
    assert!(node_text(&nodes).contains(&revision.details.sidecars[0].sha256));
}

/// The contents of every file under a directory, recursively.
fn files_under(directory: &std::path::Path) -> Vec<Vec<u8>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(files_under(&path));
        } else {
            files.push(std::fs::read(&path).unwrap());
        }
    }
    files
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

#[tokio::test]
async fn sidecars_are_redacted_before_they_are_stored_or_exported() {
    let fixture = Fixture::new();
    let token = "sk-ant-api03-SyntheticShape0123456789abcdefXYZ";
    let saved = format!(
        "Output too large. Full output saved to: /home/u/.claude/projects/-work-demo/{CLAUDE_SESSION}/tool-results/toolu_01.txt"
    );
    let messages = vec![
        user("Print the environment."),
        call("toolu_01", "env"),
        result("toolu_01", &saved),
        reply("It printed the environment."),
    ];
    // The secrets are only in the sidecar, never in the transcript.
    let sidecar = format!("HOME=/home/u\nANTHROPIC_API_KEY={SENTINEL}\nBACKUP={token}\n");
    let bytes = claude_bundle(
        &claude_lines(&messages),
        &[("toolu_01", sidecar.as_bytes())],
    );
    let environment = fixture.environment(&[("ANTHROPIC_API_KEY", SENTINEL)]);
    let mut transfer = Transfer::default();
    fixture.upload(&mut transfer, &bytes).await;
    let preview = fixture
        .inspect(&mut transfer, inspect_at(WORK, Some(environment)))
        .await
        .unwrap();
    assert_eq!(preview.redactions, 1, "the sidecar counts as one redaction");
    let receipt = fixture
        .commit(&mut transfer, commit_for(&preview, Some(environment)))
        .await
        .unwrap();
    let session = receipt.session.id;
    let revision = fixture
        .call(move |store| store.session_foreign_import(session))
        .await
        .unwrap();
    assert_eq!(revision.details.sidecars.len(), 1);
    let attached = fixture
        .services
        .blobs
        .read_range(&revision.details.sidecars[0], 0, 4096)
        .unwrap();
    let attached = String::from_utf8(attached).unwrap();
    assert_eq!(
        attached,
        "HOME=/home/u\nANTHROPIC_API_KEY=<redacted:ANTHROPIC_API_KEY>\nBACKUP=<redacted>\n"
    );
    assert!(
        node_text(&fixture.history(&receipt.session).await)
            .contains(&revision.details.sidecars[0].sha256)
    );
    for file in files_under(&fixture.state.join("blobs")) {
        assert!(!contains(&file, SENTINEL), "a blob holds the credential");
        assert!(!contains(&file, token), "a blob holds the token");
    }

    // A Quip export of the chat carries the redacted sidecar only.
    let blobs = fixture.services.blobs.clone();
    let exported = fixture
        .call(move |store| {
            let mut bytes = Vec::new();
            store.export_session_jsonl(session, &blobs, &mut bytes, now_ms())?;
            Ok(bytes)
        })
        .await;
    let mut carried = Vec::new();
    for line in String::from_utf8(exported.clone()).unwrap().lines() {
        let record: Value = serde_json::from_str(line).unwrap();
        if record["type"] == "blob_chunk" {
            carried.extend(STANDARD.decode(record["base64"].as_str().unwrap()).unwrap());
        }
    }
    assert!(contains(&carried, "<redacted:ANTHROPIC_API_KEY>"));
    for bytes in [&exported, &carried] {
        assert!(
            !contains(bytes, SENTINEL),
            "the export holds the credential"
        );
        assert!(!contains(bytes, token), "the export holds the token");
    }
}

#[tokio::test]
async fn a_long_call_is_bounded_and_what_no_record_holds_is_refused_before_commit() {
    let fixture = Fixture::new();
    let content = "x".repeat(1_200_000);
    let messages = vec![
        user("Write the data file."),
        json!({"role": "assistant", "id": "msg_w", "model": "claude-test", "content": [
            {"type": "tool_use", "id": "toolu_w", "name": "Write",
             "input": {"file_path": "/work/demo/data.txt", "content": content}}]}),
        result("toolu_w", "File written."),
        reply("Done."),
    ];
    let (preview, receipt) = fixture
        .import(&claude_bundle(&claude_lines(&messages), &[]))
        .await;
    assert!(receipt.applied);
    assert!(preview.findings.lossy >= 1, "the bounded argument is lossy");
    let text = node_text(&fixture.history(&receipt.session).await);
    assert!(text.contains("bytes of the imported argument elided"));
    assert!(!text.contains(&content));

    // A thinking block cannot move to a blob, so a message that holds one
    // too large for a journal record is refused by the inspection.
    let thinking = vec![
        user("Think hard."),
        json!({"role": "assistant", "id": "msg_t", "model": "claude-test", "content": [
            {"type": "thinking", "thinking": "t".repeat(1_100_000), "signature": "s"},
            {"type": "text", "text": "Thought."}]}),
    ];
    let mut transfer = Transfer::default();
    fixture
        .upload(&mut transfer, &claude_bundle(&claude_lines(&thinking), &[]))
        .await;
    let error = fixture
        .inspect(&mut transfer, inspect_at(WORK, None))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(
        error
            .message
            .contains("larger than one journal record holds"),
        "{}",
        error.message
    );
    let sessions = fixture.call(|store| store.list_sessions(10)).await;
    assert_eq!(sessions.len(), 1, "only the first import made a chat");
}

#[tokio::test]
async fn a_crafted_uuid_cannot_collide_with_the_fit_checkpoint() {
    let fixture = Fixture::new();
    let mut messages = Vec::new();
    for turn in 0..40 {
        messages.push(user(&format!("Request {turn}: {}", "detail ".repeat(200))));
        messages.push(reply(&format!("Answer {turn}: {}", "words ".repeat(200))));
    }
    let lines = String::from_utf8(claude_lines(&messages))
        .unwrap()
        .replace("00000000-0000-4000-8000-000000000002", "fit");
    let environment = fixture.environment(&[("PATH", "/usr/bin")]);
    let mut transfer = Transfer::default();
    fixture
        .upload(&mut transfer, &claude_bundle(lines.as_bytes(), &[]))
        .await;
    let mut inspect = inspect_at(WORK, Some(environment));
    inspect.policy.budget_tokens = Some(20_000);
    let preview = fixture.inspect(&mut transfer, inspect).await.unwrap();
    assert!(preview.fit.is_some());
    let receipt = fixture
        .commit(&mut transfer, commit_for(&preview, Some(environment)))
        .await
        .unwrap();
    assert!(receipt.applied);
    assert!(receipt.checkpoint, "the fit wrote a checkpoint");
}

#[tokio::test]
async fn an_unfitted_import_still_lists_the_prompts_left_out() {
    let mut fixture = Fixture::new();
    let environment = fixture.environment(&[("PATH", "/usr/bin")]);
    let unfitted = |cwd: &str| ForeignInspect {
        fit: FitMode::None,
        ..inspect_at(cwd, Some(environment))
    };
    // Prompts before Claude Code's own compaction.
    let Some(transcript) = repository_fixture("claude/compaction.input.jsonl") else {
        return;
    };
    let bytes = claude_bundle(&transcript, &[]);
    let mut transfer = Transfer::default();
    fixture.upload(&mut transfer, &bytes).await;
    let preview = fixture
        .inspect(&mut transfer, unfitted(WORK))
        .await
        .unwrap();
    assert!(preview.fit.is_none(), "nothing was fitted");
    assert!(
        preview
            .notices
            .iter()
            .any(|notice| notice.contains("listed by text only")),
        "{:?}",
        preview.notices
    );
    let receipt = fixture
        .commit(&mut transfer, commit_for(&preview, Some(environment)))
        .await
        .unwrap();
    assert!(receipt.checkpoint, "an index checkpoint was written");
    let nodes = fixture.history(&receipt.session).await;
    let NodePayload::Compaction { summary, .. } = &nodes.last().unwrap().payload else {
        panic!("the head is the index checkpoint");
    };
    assert!(summary.contains("Set up the project."), "{summary}");
    // Every imported node stays in the chat's context.
    let projected = quip_agent::context::project_native(&nodes).unwrap();
    assert!(projected.issues.is_empty());
    let first = nodes
        .iter()
        .position(|node| matches!(&node.payload, NodePayload::Message(message) if message.role == Role::User))
        .unwrap();
    assert!(
        projected
            .message_source_ids()
            .any(|id| id == nodes[first].id)
    );

    // Turns before the materialization window.
    fixture.services.foreign.window = WindowLimits {
        max_entries: 4,
        max_bytes: 64 * 1024 * 1024,
    };
    let mut messages = Vec::new();
    for turn in 0..4 {
        messages.push(user(&format!("Request {turn}.")));
        messages.push(reply(&format!("Answer {turn}.")));
    }
    let bytes = claude_bundle(&claude_lines(&messages), &[]);
    let mut transfer = Transfer::default();
    fixture.upload(&mut transfer, &bytes).await;
    let preview = fixture
        .inspect(&mut transfer, unfitted(WORK))
        .await
        .unwrap();
    let receipt = fixture
        .commit(&mut transfer, commit_for(&preview, Some(environment)))
        .await
        .unwrap();
    let text = node_text(&fixture.history(&receipt.session).await);
    assert!(text.contains("Request 0."), "the indexed prompt is listed");
    assert!(text.contains("Answer 3."));
    assert!(!text.contains("Answer 0."));
}

#[test]
fn a_read_only_import_says_its_earlier_prompts_are_not_in_the_chat() {
    let facts = SourceFacts {
        turns: 9,
        materialized_from_turn: 6,
        ..SourceFacts::default()
    };
    let extras = ReadExtras {
        recorded: None,
        missing_sidecars: 0,
        prior: true,
        compacted: 2,
        unmaterialized: 3,
        oversized_lines: 0,
    };
    let limits = (LineLimits::default(), WindowLimits::default());
    let inspect = inspect_at(WORK, None);
    let text = |read_only| {
        notices(
            limits,
            ExternalAgent::ClaudeCode,
            &facts,
            &extras,
            &ReimportStatus::New,
            read_only,
            &inspect,
        )
        .join("\n")
    };
    let writable = text(false);
    assert!(writable.contains("the 2 prompts before it are listed by text only"));
    assert!(writable.contains("the 3 turns before them are listed by their prompts only"));
    let read_only = text(true);
    assert!(read_only.contains("the 2 prompts before it are not in this read-only chat"));
    assert!(read_only.contains("the 3 turns before them are not in this read-only chat"));
    assert!(!read_only.contains("listed"));
}

#[tokio::test]
async fn transcript_limits_skip_lines_window_turns_and_refuse_huge_files() {
    let fixture = Fixture::new();
    // More lines than one transcript may have.
    let lines = "{}\n".repeat(1_000_001);
    let mut transfer = Transfer::default();
    fixture
        .upload(&mut transfer, &claude_bundle(lines.as_bytes(), &[]))
        .await;
    let error = fixture
        .inspect(&mut transfer, inspect_at(WORK, None))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(error.message.contains("1000000 lines"), "{}", error.message);

    // A line one byte over 8 MiB is skipped and reported.
    let mut bytes = claude_lines(&conversation());
    let padding = lines::MAX_LINE_BYTES + 1 - b"{\"type\":\"summary\",\"x\":\"\"}".len();
    bytes.extend_from_slice(b"{\"type\":\"summary\",\"x\":\"");
    bytes.extend(std::iter::repeat_n(b'a', padding));
    bytes.extend_from_slice(b"\"}\n");
    let (preview, receipt) = fixture.import(&claude_bundle(&bytes, &[])).await;
    assert!(receipt.applied);
    assert!(preview.findings.lossy >= 1);
    assert!(
        preview
            .notices
            .iter()
            .any(|notice| notice == "1 lines over 8 MiB were skipped."),
        "{:?}",
        preview.notices
    );
}

#[tokio::test]
async fn a_large_session_imports_its_newest_window_with_a_notice() {
    let mut fixture = Fixture::new();
    fixture.services.foreign.window = WindowLimits {
        max_entries: 8,
        max_bytes: 64 * 1024 * 1024,
    };
    let mut messages = Vec::new();
    for turn in 0..6 {
        messages.push(user(&format!("Request {turn}.")));
        messages.push(reply(&format!("Answer {turn}.")));
    }
    let (preview, receipt) = fixture
        .import(&claude_bundle(&claude_lines(&messages), &[]))
        .await;
    assert_eq!(preview.turns, 6);
    assert_eq!(preview.materialized_from_turn, 3);
    assert!(
        preview
            .notices
            .iter()
            .any(|notice| notice.contains("turns 3 to 6")),
        "{:?}",
        preview.notices
    );
    let text = node_text(&fixture.history(&receipt.session).await);
    assert!(text.contains("Answer 5."));
    assert!(!text.contains("Answer 0."));
}

#[tokio::test]
async fn an_unanswered_call_is_imported_inert_and_read_only_needs_no_fit() {
    let fixture = Fixture::new();
    let messages = vec![user("Delete the cache."), call("toolu_09", "rm -rf cache")];
    let (preview, receipt) = fixture
        .import(&claude_bundle(&claude_lines(&messages), &[]))
        .await;
    assert!(!preview.read_only);
    assert!(preview.findings.lossy >= 1, "the synthetic result is lossy");
    let nodes = fixture.history(&receipt.session).await;
    let results: Vec<&ConversationNode> = nodes
        .iter()
        .filter(|node| {
            matches!(&node.payload, NodePayload::Message(message) if message.role == Role::Tool)
        })
        .collect();
    assert_eq!(results.len(), 1, "the call has a synthetic result");
}
