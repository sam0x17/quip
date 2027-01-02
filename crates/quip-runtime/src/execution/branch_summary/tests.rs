use super::*;
use crate::{
    capacity::ContextCapacity,
    engine::{EngineRoutes, omlx::ManagedInference},
    execution::tests::Fixture,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

#[tokio::test]
async fn manual_summary_rejects_lost_protection_after_provider_work() {
    let f = Fixture::new().await;
    let provider = quip_models::ModelProvider::OpenAiChat(f.supervisor.config.provider.clone());
    let vault = quip_secrets::active::Vault::default();
    let key = quip_types::secret_use::Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    let secrets = quip_agent::redact::SecretRedactor::default().with_active(vault.filter());
    let summarizer = LiveSummarizer::new(&provider, None, &SecurityPreferences::default, &|| false)
        .with_secrets(Some(&secrets));
    vault.insert_bytes(key.clone(), b"fixture").unwrap();
    assert!(verify_summary_filter(&summarizer).is_ok());
    assert!(vault.clear(&key));
    assert_eq!(
        verify_summary_filter(&summarizer).unwrap_err().code,
        ErrorCode::Conflict
    );
}

const MODEL: &str = "qwen4-abliterated";
const CHAT: &str = "/v1/chat/completions";

#[tokio::test]
async fn manual_compaction_reads_only_authorized_parent_memory() {
    let fixture = Fixture::new().await;
    let run = fixture.begin().await;
    let session = run.session_id;
    let child = crate::execution::tests::coordinated_child(&fixture, &run).await;
    let coordination = &fixture.supervisor.coordination;
    for (id, text) in [(session, "Parent note"), (child, "Child note")] {
        let working = coordination.memory.working(id).unwrap();
        std::fs::write(working.path(), text).unwrap();
        working.flush().unwrap();
    }
    let vault = quip_secrets::active::Vault::default();
    let key = quip_types::secret_use::Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    let secrets =
        Arc::new(quip_agent::redact::SecretRedactor::default().with_active(vault.filter()));
    let read = |id| read_memory(&fixture.journal, coordination, id, &secrets, None);
    assert_eq!(read(session).await.as_deref(), Some("Parent note"));
    assert_eq!(read(child).await, None);
    vault.insert_bytes(key.clone(), b"fixture").unwrap();
    assert_eq!(read(session).await, None);
    assert!(vault.clear(&key));
    assert_eq!(read(session).await.as_deref(), Some("Parent note"));
    fixture
        .command(Command::SetChatTools {
            session_id: session,
            expected_revision: 0,
            flags: ToolFlags {
                exclude: vec!["read".into()],
                ..ToolFlags::default()
            },
        })
        .await;
    assert_eq!(read(session).await, None);
    assert_eq!(coordination.memory.read(session).unwrap(), "Parent note");
}

async fn start(branch: bool) -> (Fixture, TcpListener, SummaryRequest) {
    start_with_settings(branch, None).await
}

async fn start_with_settings(
    branch: bool,
    settings: Option<Arc<crate::settings::LiveSettings>>,
) -> (Fixture, TcpListener, SummaryRequest) {
    start_with_observer(branch, settings, false).await
}

async fn start_with_observer(
    branch: bool,
    settings: Option<Arc<crate::settings::LiveSettings>>,
    observer: bool,
) -> (Fixture, TcpListener, SummaryRequest) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut fixture = Fixture::with(|_, config| {
        config.configure_chat_models("oMLX", [MODEL]);
        config.policy = CompactionPolicy::for_capacity(65_536, 8_192).unwrap();
        config.policy.chunk_bytes = 4096;
        config.capacity = ContextCapacity::configured(65_536);
        config.retry = RetryPolicy {
            base_delay_ms: 1,
            ..RetryPolicy::BASELINE
        };
        config.managed_inference = Some(ManagedInference::variable_row_fixture(port));
        let capacity = Arc::new(GenerationCapacity::new(config));
        config.engine_routes = Some(Arc::new(EngineRoutes::launched(
            config.managed_inference.take().unwrap(),
            capacity,
        )));
    })
    .await;
    fixture.supervisor.live_settings = settings;
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    fixture
        .command(Command::CreateSession {
            id: session_id,
            branch_id,
            parent_id: None,
            cwd: fixture.directory.path().to_str().unwrap().into(),
            name: "summary retry".into(),
            environment: None,
            tools: None,
        })
        .await;
    let node_id = NodeId::new();
    for (id, text) in [
        (node_id, "x".repeat(6000)),
        (NodeId::new(), "recent".into()),
    ] {
        let current = fixture
            .journal
            .call(move |store| store.get_branch(branch_id))
            .await
            .unwrap();
        fixture
            .command(Command::AppendNode {
                session_id,
                branch_id,
                expected_revision: current.context_revision,
                id,
                payload: NodePayload::Message(Message::text(Role::User, text)),
                lease: None,
                consume_mail: None,
            })
            .await;
    }
    let (expected_revision, expected_context_revision) = fixture
        .journal
        .call(move |store| {
            Ok((
                store.get_session(session_id)?.metadata_revision,
                store.get_branch(branch_id)?.context_revision,
            ))
        })
        .await
        .unwrap();
    let request = if branch {
        SummaryRequest::Branch(BranchSummaryRequest {
            id: CommandId::new(),
            session_id,
            expected_revision,
            expected_context_revision,
            node_id,
            branch_id: BranchId::new(),
            summary_node_id: NodeId::new(),
            instructions: Some("verify".into()),
        })
    } else {
        SummaryRequest::Compaction(CompactionRequest {
            id: CommandId::new(),
            session_id,
            expected_revision,
            expected_context_revision,
            summary_node_id: NodeId::new(),
            instructions: Some("verify".into()),
        })
    };
    if observer {
        fixture
            .journal
            .call(move |store| {
                store.set_observer_settings(
                    session_id,
                    quip_types::ObserverSettings {
                        enabled: true,
                        context_percent: 10,
                    },
                )
            })
            .await
            .unwrap();
    }
    let running = fixture
        .supervisor
        .summary(request.clone(), true, false, None)
        .await
        .unwrap();
    assert!(
        matches!(
            running,
            ServerResult::Compaction(CompactionStatus::Running)
                | ServerResult::BranchSummary(BranchSummaryStatus::Running)
        ),
        "{running:?}"
    );
    (fixture, listener, request)
}

async fn receive(listener: &TcpListener, path: &str) -> (TcpStream, Value) {
    let mut reader = BufReader::new(listener.accept().await.unwrap().0);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.starts_with(&format!("POST {path} ")));
    let mut size = None;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            size = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; size.unwrap()];
    reader.read_exact(&mut body).await.unwrap();
    (reader.into_inner(), serde_json::from_slice(&body).unwrap())
}

async fn reply(mut socket: TcpStream, status: &str, kind: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

async fn answer(socket: TcpStream, content: &str, reason: &str) {
    let event = json!({"choices":[{"index":0,"delta":{"content":content},"finish_reason":reason}]});
    reply(
        socket,
        "200 OK",
        "text/event-stream",
        &format!("data: {event}\n\ndata: [DONE]\n\n"),
    )
    .await;
}

async fn finish(supervisor: &mut Supervisor, request: SummaryRequest) -> ServerResult {
    let result = supervisor
        .branch_summaries
        .tasks
        .join_next_with_id()
        .await
        .unwrap();
    supervisor.finish_branch_summary(result).await;
    supervisor
        .summary(request, false, false, None)
        .await
        .unwrap()
}

#[tokio::test]
async fn manual_compaction_supplies_notes_only_on_the_requested_retry() {
    timeout(Duration::from_secs(5), async {
        let (mut fixture, listener, request) = start(false).await;
        let session = request.session_id();
        let notes = fixture
            .supervisor
            .coordination
            .memory
            .working(session)
            .unwrap();
        let marker = "Orchard review is on Thursday";
        std::fs::write(notes.path(), marker).unwrap();
        notes.flush().unwrap();
        let (count, _) = receive(&listener, "/v1/tokenize").await;
        reply(
            count,
            "200 OK",
            "application/json",
            r#"{"count":3,"tokens":[1,2,3],"max_model_len":65536}"#,
        )
        .await;
        let (first, body) = receive(&listener, CHAT).await;
        assert!(!body["messages"].to_string().contains(marker));
        let event = json!({"choices":[{
            "index": 0,
            "delta": {"tool_calls":[{
                "index":0, "id":"call_notes", "type":"function",
                "function":{"name":"read","arguments":r#"{"path":"MEMORY.md"}"#}
            }]},
            "finish_reason":"tool_calls"
        }]});
        reply(
            first,
            "200 OK",
            "text/event-stream",
            &format!("data: {event}\n\ndata: [DONE]\n\n"),
        )
        .await;
        let (retry, body) = receive(&listener, CHAT).await;
        assert!(body["messages"].to_string().contains(marker));
        assert!(body["tools"].is_null() || body["tools"] == json!([]));
        answer(retry, "Prior work.", "stop").await;
        let (second, body) = receive(&listener, CHAT).await;
        assert!(!body["messages"].to_string().contains(marker));
        answer(second, "Continue the review.", "stop").await;
        let status = finish(&mut fixture.supervisor, request).await;
        assert!(
            matches!(
                status,
                ServerResult::Compaction(CompactionStatus::Completed(_))
            ),
            "{status:?}"
        );
        assert_eq!(
            fixture
                .supervisor
                .coordination
                .memory
                .read(session)
                .unwrap(),
            marker
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn manual_compaction_applies_one_tool_free_observer_edit_before_publication() {
    timeout(Duration::from_secs(5), async {
        for change in [None, Some(false), Some(true)] {
            review_manual_compaction(change).await;
        }
    })
    .await
    .unwrap();
}

async fn review_manual_compaction(change_during_review: Option<bool>) {
    let (mut fixture, listener, request) = start_with_observer(false, None, true).await;
    let session = request.session_id();
    let (count, _) = receive(&listener, "/v1/tokenize").await;
    reply(
        count,
        "200 OK",
        "application/json",
        r#"{"count":3,"tokens":[1,2,3],"max_model_len":65536}"#,
    )
    .await;
    let (first, _) = receive(&listener, CHAT).await;
    answer(first, "Prior work.", "stop").await;
    let (second, draft) = receive(&listener, CHAT).await;
    if change_during_review == Some(false) {
        fixture
            .journal
            .call(move |store| {
                store.set_observer_settings(session, quip_types::ObserverSettings::default())
            })
            .await
            .unwrap();
    }
    answer(second, "Continue the the date audit.", "stop").await;
    if change_during_review != Some(false) {
        let (review, body) = receive(&listener, CHAT).await;
        assert_eq!(body["model"], draft["model"]);
        assert!(body["tools"].is_null() || body["tools"] == json!([]));
        assert!(body["max_tokens"].as_u64().unwrap() <= 1024);
        assert!(body["messages"][0].to_string().contains("observer"));
        let input = body["messages"][2].to_string();
        assert!(input.contains("Continue the the date audit."));
        assert!(input.contains("recent"));
        assert!(!input.contains("xxxxxxxx"));
        if change_during_review == Some(true) {
            fixture
                .journal
                .call(move |store| {
                    store.set_observer_settings(
                        session,
                        quip_types::ObserverSettings {
                            enabled: true,
                            context_percent: 5,
                        },
                    )
                })
                .await
                .unwrap();
        }
        answer(
            review,
            r#"{"before":"Continue the the date audit.","after":"Continue the date audit."}"#,
            "stop",
        )
        .await;
    }
    let status = finish(&mut fixture.supervisor, request.clone()).await;
    assert!(
        matches!(
            status,
            ServerResult::Compaction(CompactionStatus::Completed(_))
        ),
        "{status:?}"
    );
    let SummaryRequest::Compaction(done) = request else {
        unreachable!()
    };
    let node = fixture
        .journal
        .call(move |store| store.get_session_node(done.session_id, done.summary_node_id))
        .await
        .unwrap();
    let NodePayload::Compaction {
        summary,
        controller_notes,
        ..
    } = node.payload
    else {
        panic!("expected compaction");
    };
    let edit = controller_notes.and_then(|notes| notes.observer_edit);
    if change_during_review.is_some() {
        assert_eq!(edit, None);
        assert!(summary.contains("Continue the the date audit."));
    } else {
        assert_eq!(edit, Some(quip_types::ObserverEdit::ShortenedSummary));
        assert!(summary.contains("Continue the date audit."));
    }
}

#[tokio::test]
async fn cancelling_manual_compaction_interrupts_an_unanswered_system_count() {
    cancel_held(false, "/v1/tokenize").await;
}

#[tokio::test]
async fn cancelling_a_branch_summary_drops_the_stream_but_drains_the_sent_row() {
    cancel_held(true, CHAT).await;
}

async fn cancel_held(branch: bool, path: &str) {
    let (mut fixture, listener, request) = start(branch).await;
    let supervisor = &mut fixture.supervisor;
    let (mut socket, _) = timeout(Duration::from_secs(5), receive(&listener, path))
        .await
        .unwrap();
    supervisor
        .summary(request.clone(), false, true, None)
        .await
        .unwrap();
    let status = timeout(Duration::from_secs(2), finish(supervisor, request.clone()))
        .await
        .expect("cancellation waited for the backend");
    assert!(
        matches!(
            status,
            ServerResult::Compaction(CompactionStatus::Cancelled)
                | ServerResult::BranchSummary(BranchSummaryStatus::Cancelled)
        ),
        "{status:?}"
    );
    // A tokenizer call owns no stream. A dispatched summary keeps its
    // charge until the backend confirms it has stopped.
    let routes = supervisor.config.engine_routes.as_ref().unwrap();
    assert_eq!(routes.is_idle(), !branch);
    assert!(
        fixture
            .journal
            .call(move |store| request.replay(store))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        timeout(Duration::from_secs(2), socket.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

async fn resume(branch: bool) {
    let (mut fixture, listener, request) = start(branch).await;
    let routes = fixture.supervisor.config.engine_routes.clone().unwrap();
    if !branch {
        let (count, _) = receive(&listener, "/v1/tokenize").await;
        reply(
            count,
            "200 OK",
            "application/json",
            r#"{"count":3,"tokens":[1,2,3],"max_model_len":65536}"#,
        )
        .await;
    }
    // Accept one chunk, truncate the next, then refuse its larger retry.
    let (first, _) = receive(&listener, CHAT).await;
    answer(first, "accepted", "stop").await;
    let (second, body) = receive(&listener, CHAT).await;
    assert_eq!(body["max_tokens"], 4096);
    answer(second, "unfinished", "length").await;
    let (refused, before) = receive(&listener, CHAT).await;
    assert_eq!(before["max_tokens"], 8192);
    assert!(before["messages"].to_string().contains("accepted"));

    // Only a refusal overlapping another dispatched stream is pool pressure.
    let sibling = routes
        .route_model(SessionId::new(), None, false, MODEL, Some(8192))
        .await
        .unwrap();
    let gate = sibling.gate.as_ref().unwrap();
    let lease = gate.acquire().unwrap();
    gate.check_dispatch().await.unwrap();
    let pool = gate.pool().unwrap();
    pool.settle(1024, 1024).unwrap().await.unwrap();
    pool.begin(1024, 1024).unwrap();
    pool.dispatched().unwrap();
    reply(
        refused,
        "507 Insufficient Storage",
        "application/json",
        r#"{"error":{"message":"model exceeds memory ceiling"}}"#,
    )
    .await;
    pool.end(None);
    drop((lease, sibling));

    let (retry, after) = receive(&listener, CHAT).await;
    assert_eq!(routes.pool_status(MODEL).unwrap().max_requests, Some(1));
    assert_eq!(after["max_tokens"], before["max_tokens"]);
    assert!(after["messages"].to_string().contains("accepted"));
    assert!(
        before["messages"][2]
            .to_string()
            .contains("Transcript segment:")
    );
    assert_eq!(after["messages"][2], before["messages"][2]);
    answer(retry, "complete", "stop").await;
    let status = finish(&mut fixture.supervisor, request.clone()).await;
    assert!(
        matches!(
            status,
            ServerResult::Compaction(CompactionStatus::Completed(_))
                | ServerResult::BranchSummary(BranchSummaryStatus::Completed(_))
        ),
        "{status:?}"
    );
    assert!(
        fixture
            .journal
            .call(move |store| request.replay(store))
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn branch_summary_resumes_the_refused_chunk_and_budget() {
    timeout(Duration::from_secs(5), resume(true)).await.unwrap();
}

#[tokio::test]
async fn manual_compaction_resumes_the_refused_chunk_and_budget() {
    timeout(Duration::from_secs(5), resume(false))
        .await
        .unwrap();
}

#[tokio::test]
async fn manual_compaction_rechecks_marking_after_the_system_count() {
    timeout(Duration::from_secs(5), enable_marking(false))
        .await
        .unwrap();
}

#[tokio::test]
async fn branch_summary_rechecks_marking_between_chunks() {
    timeout(Duration::from_secs(5), enable_marking(true))
        .await
        .unwrap();
}

async fn enable_marking(branch: bool) {
    use crate::settings::{LiveSettings, Settings, SettingsBaseline, SettingsStore};

    let root = tempfile::tempdir().unwrap();
    let store = SettingsStore::open(root.path().join("config")).unwrap();
    let live = Arc::new(LiveSettings::new(SettingsBaseline::new(
        store.clone(),
        None,
        Settings {
            security: quip_types::SecurityPreferences::OFF,
            ..Settings::default()
        },
    )));
    let (mut fixture, listener, request) = start_with_settings(branch, Some(live)).await;
    if branch {
        let (first, body) = receive(&listener, CHAT).await;
        assert!(!body["messages"][0].to_string().contains("<untrusted-ID"));
        store.initialize(Settings::default()).unwrap();
        answer(first, "old summary", "stop").await;
    } else {
        let (count, _) = receive(&listener, "/v1/tokenize").await;
        store.initialize(Settings::default()).unwrap();
        reply(
            count,
            "200 OK",
            "application/json",
            r#"{"count":3,"tokens":[1,2,3],"max_model_len":65536}"#,
        )
        .await;
    }
    // Changing the trust boundary invalidates the previous chunk too.
    let (first, body) = receive(&listener, CHAT).await;
    assert!(body["messages"][0].to_string().contains("<untrusted-ID"));
    assert!(!body["messages"].to_string().contains("old summary"));
    answer(first, "marked summary", "stop").await;
    let (second, body) = receive(&listener, CHAT).await;
    assert!(body["messages"][0].to_string().contains("<untrusted-ID"));
    assert!(body["messages"].to_string().contains("marked summary"));
    answer(second, "complete", "stop").await;
    let status = finish(&mut fixture.supervisor, request).await;
    assert!(
        matches!(
            status,
            ServerResult::Compaction(CompactionStatus::Completed(_))
                | ServerResult::BranchSummary(BranchSummaryStatus::Completed(_))
        ),
        "{status:?}"
    );
}
