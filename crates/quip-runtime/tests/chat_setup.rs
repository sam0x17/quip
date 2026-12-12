#![cfg(feature = "client")]
//! The requests `chat_setup` makes, against a scripted daemon: which reads
//! it needs, and that it rereads and retries a write once after another
//! client's change, but not twice.

use quip_runtime::{
    Client, RuntimeError, RuntimePaths,
    chat_setup::{self, ChatSetup, ModelChoice, ModelRequest, PreparedSetup},
};
use quip_types::*;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    time::timeout,
};

type Reply = Result<ServerResult, ProtocolError>;

/// Answers each request with the next scripted reply and returns the
/// requests it saw.
async fn scripted(
    replies: Vec<Reply>,
    exercise: impl AsyncFnOnce(&mut Client),
) -> Vec<ClientAction> {
    let directory = tempfile::Builder::new()
        .prefix("quip-setup-")
        .tempdir_in("/tmp")
        .unwrap();
    let paths = RuntimePaths::new(directory.path(), directory.path().join("config")).unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream: BufReader<UnixStream> = BufReader::new(stream);
        let mut seen = Vec::new();
        for result in replies {
            let mut frame = Vec::new();
            assert!(stream.read_until(b'\n', &mut frame).await.unwrap() > 0);
            let request: ClientRequest = serde_json::from_slice(&frame).unwrap();
            seen.push(request.action);
            let mut bytes = serde_json::to_vec(&ServerResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                result,
            })
            .unwrap();
            bytes.push(b'\n');
            stream.get_mut().write_all(&bytes).await.unwrap();
        }
        seen
    });
    timeout(Duration::from_secs(10), async {
        let mut client = Client::connect(&paths).await.unwrap();
        exercise(&mut client).await;
        drop(client);
        server.await.unwrap()
    })
    .await
    .unwrap()
}

fn state(session_id: SessionId, revision: Revision) -> ChatModelState {
    ChatModelState {
        session_id,
        preferences: ChatModelPreferences {
            revision,
            ..ChatModelPreferences::default()
        },
        models: vec![ChatModel {
            id: "primary".into(),
            name: "primary".into(),
            provider: "OpenAI-compatible".into(),
            thinking_levels: vec![ReasoningLevel::Off, ReasoningLevel::High],
            ..ChatModel::default()
        }],
        display: DisplayProfile {
            model: "primary".into(),
            thinking: "high".into(),
            context_tokens: 65_536,
            automatic_compaction: true,
            context_policy: None,
        },
        context_limit: 65_536,
        context_choices: vec![65_536],
        context_reason: String::new(),
        context_hint: String::new(),
        context_conservative: false,
        default_thinking: Some(ReasoningLevel::High),
        thinking_default: Some("high".into()),
        switch_thinking: Default::default(),
        providers: Vec::new(),
    }
}

fn conflict() -> Reply {
    Err(ProtocolError::new(
        ErrorCode::Conflict,
        "chat model settings changed",
    ))
}

fn off() -> PreparedSetup {
    PreparedSetup {
        models: ModelChoice {
            model: None,
            thinking: Some(ThinkingLevel::Off),
        },
        name: None,
        approve: None,
    }
}

#[tokio::test]
async fn a_thinking_flag_alone_needs_no_catalog() {
    let seen = scripted(Vec::new(), async |client| {
        let setup = ChatSetup {
            models: ModelRequest {
                thinking: Some(ThinkingLevel::High),
                ..ModelRequest::default()
            },
            name: None,
            approve: None,
        };
        let (prepared, diagnostics) = chat_setup::prepare(client, &setup).await.unwrap();
        assert!(diagnostics.is_empty());
        assert_eq!(prepared.models.thinking, Some(ThinkingLevel::High));
    })
    .await;
    assert!(seen.is_empty());
}

#[tokio::test]
async fn a_conflicting_write_is_reread_and_retried_once() {
    let id = SessionId::new();
    let seen = scripted(
        vec![
            Ok(ServerResult::ChatModels(state(id, 4))),
            conflict(),
            Ok(ServerResult::ChatModels(state(id, 5))),
            Ok(ServerResult::ChatModels(state(id, 6))),
        ],
        async |client| chat_setup::apply(client, id, &off(), false).await.unwrap(),
    )
    .await;
    let writes: Vec<Revision> = seen
        .iter()
        .filter_map(|action| match action {
            ClientAction::SetChatModels(update) => {
                assert_eq!(
                    update.change,
                    ChatModelChange::Thinking(ReasoningLevel::Off)
                );
                Some(update.expected_revision)
            }
            ClientAction::GetChatModels { session_id } => {
                assert_eq!(*session_id, id);
                None
            }
            other => panic!("unexpected request {other:?}"),
        })
        .collect();
    assert_eq!(writes, [4, 5]);
}

#[tokio::test]
async fn a_second_conflict_is_reported() {
    let id = SessionId::new();
    let seen = scripted(
        vec![
            Ok(ServerResult::ChatModels(state(id, 4))),
            conflict(),
            Ok(ServerResult::ChatModels(state(id, 5))),
            conflict(),
        ],
        async |client| {
            let error = chat_setup::apply(client, id, &off(), false)
                .await
                .unwrap_err();
            assert!(
                matches!(&error, RuntimeError::Remote(error) if error.code == ErrorCode::Conflict),
                "{error}"
            );
        },
    )
    .await;
    assert_eq!(seen.len(), 4);
}

/// A root chat's trust view of `/work`, undecided, whose one new MCP server
/// gives the folder `digest`.
fn trust_view(session_id: SessionId, digest: &str) -> ProjectTrustView {
    ProjectTrustView {
        session_id,
        root: "/work".into(),
        parent: Some("/".into()),
        saved: None,
        session_grant: None,
        folder: FolderDecision {
            trusted: false,
            source: DecisionSource::Undecided,
        },
        effective_trusted: false,
        child_of: None,
        policy: DefaultProjectTrust::Ask,
        prompt: Some(TrustPromptReason::FirstSeen),
        manifest_digest: digest.into(),
        resources: vec![ProjectResourceInfo {
            id: "mcp/notes".into(),
            kind: ProjectResourceKind::McpStdio,
            name: "notes".into(),
            source: ".quip/mcp.json".into(),
            summary: "./server.sh".into(),
            state: ResourceTrustState::New,
            admitted: false,
        }],
        omitted_resources: 0,
        diagnostics: Vec::new(),
        store_problem: None,
    }
}

fn trust(view: ProjectTrustView) -> Reply {
    Ok(ServerResult::ProjectTrust(Box::new(view)))
}

fn approve(trusted: bool) -> PreparedSetup {
    PreparedSetup {
        approve: Some(trusted),
        ..PreparedSetup::default()
    }
}

/// The choice, folder and digest of each trust write in `seen`, and `read`
/// for each trust read.
fn trust_requests(seen: &[ClientAction]) -> Vec<String> {
    seen.iter()
        .map(|action| match action {
            ClientAction::GetProjectTrust { .. } => "read".to_owned(),
            ClientAction::SetProjectTrust(update) => format!(
                "{:?} {} {}",
                update.choice, update.root, update.expected_manifest_digest
            ),
            other => panic!("unexpected request {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn approve_trusts_what_the_daemon_shows_and_reads_again_once_after_a_change() {
    let id = SessionId::new();
    let seen = scripted(
        vec![
            trust(trust_view(id, "sha256:1")),
            Err(ProtocolError::new(
                ErrorCode::Conflict,
                "project resources changed; review them again",
            )),
            trust(trust_view(id, "sha256:2")),
            trust(trust_view(id, "sha256:2")),
        ],
        async |client| {
            chat_setup::apply(client, id, &approve(true), false)
                .await
                .unwrap()
        },
    )
    .await;
    assert_eq!(
        trust_requests(&seen),
        [
            "read",
            "TrustSession /work sha256:1",
            "read",
            "TrustSession /work sha256:2"
        ]
    );
}

#[tokio::test]
async fn no_approve_refuses_the_folder_for_the_chat_and_leaves_a_child_to_its_root() {
    let id = SessionId::new();
    let seen = scripted(
        vec![
            trust(trust_view(id, "sha256:1")),
            trust(trust_view(id, "sha256:1")),
        ],
        async |client| {
            chat_setup::apply(client, id, &approve(false), true)
                .await
                .unwrap()
        },
    )
    .await;
    assert_eq!(
        trust_requests(&seen),
        ["read", "UntrustSession /work sha256:1"]
    );

    let child = ProjectTrustView {
        child_of: Some(SessionId::new()),
        ..trust_view(id, "sha256:1")
    };
    let seen = scripted(vec![trust(child)], async |client| {
        chat_setup::apply(client, id, &approve(true), false)
            .await
            .unwrap()
    })
    .await;
    assert_eq!(trust_requests(&seen), ["read"]);
}

#[tokio::test]
async fn a_folder_with_nothing_to_start_or_already_untrusted_gets_no_chat_decision() {
    let id = SessionId::new();
    let empty = ProjectTrustView {
        resources: Vec::new(),
        prompt: None,
        effective_trusted: true,
        ..trust_view(id, "sha256:0")
    };
    for trusted in [true, false] {
        let seen = scripted(vec![trust(empty.clone())], async |client| {
            chat_setup::apply(client, id, &approve(trusted), true)
                .await
                .unwrap()
        })
        .await;
        assert_eq!(trust_requests(&seen), ["read"], "approve {trusted}");
    }

    let denied = ProjectTrustView {
        saved: Some(SavedTrustDecision {
            path: "/work".into(),
            trusted: false,
            inherited: false,
        }),
        folder: FolderDecision {
            trusted: false,
            source: DecisionSource::Record {
                path: "/work".into(),
            },
        },
        prompt: None,
        ..trust_view(id, "sha256:1")
    };
    let seen = scripted(vec![trust(denied.clone())], async |client| {
        chat_setup::apply(client, id, &approve(false), true)
            .await
            .unwrap()
    })
    .await;
    assert_eq!(trust_requests(&seen), ["read"]);
    // --approve overrides the folder's decision for the chat.
    let seen = scripted(vec![trust(denied.clone()), trust(denied)], async |client| {
        chat_setup::apply(client, id, &approve(true), true)
            .await
            .unwrap()
    })
    .await;
    assert_eq!(
        trust_requests(&seen),
        ["read", "TrustSession /work sha256:1"]
    );
}

#[tokio::test]
async fn a_daemon_without_project_trust_has_no_notice_but_a_lost_connection_is_an_error() {
    let id = SessionId::new();
    let unread = Err(ProtocolError::new(
        ErrorCode::InvalidRequest,
        "the daemon cannot read this request",
    ));
    scripted(vec![unread], async |client| {
        assert_eq!(
            chat_setup::read_trust_notice(client, id).await.unwrap(),
            None
        );
    })
    .await;
    // The scripted daemon hangs up without answering.
    scripted(Vec::new(), async |client| {
        assert!(chat_setup::read_trust_notice(client, id).await.is_err());
    })
    .await;
    // A daemon that drains to stop refuses the read, and the refusal comes
    // back so that print mode reads the notice from the next daemon.
    let draining = Err(ProtocolError::new(
        ErrorCode::Busy,
        SHUTDOWN_ADMISSION_CLOSED,
    ));
    scripted(vec![draining], async |client| {
        let error = chat_setup::read_trust_notice(client, id).await.unwrap_err();
        assert!(quip_runtime::daemon_state::is_draining(&error), "{error}");
    })
    .await;
}
