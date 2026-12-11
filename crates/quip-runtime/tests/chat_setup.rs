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
