use super::*;
use crate::secrets::active::Vault;
use quip_models::PartialToolCall;
use quip_types::{CommandId, ItemReplay, ToolDefinition, secret_use::Reference};
use serde_json::json;
use std::num::NonZeroU64;

fn fixture() -> (Vault<Reference>, SecretRedactor) {
    let vault = Vault::default();
    let secrets = SecretRedactor::default().with_active(vault.filter());
    vault
        .insert_bytes(
            Reference::new(CommandId::new(), NonZeroU64::MIN),
            b"fixture-key",
        )
        .unwrap();
    (vault, secrets)
}

#[test]
fn secret_numbers_are_hidden_in_data_and_omit_only_the_affected_schema() {
    let (vault, secrets) = fixture();
    let id = Reference::new(CommandId::new(), NonZeroU64::MIN);
    vault.insert_bytes(id.clone(), b"47029").unwrap();
    let raw = json!({"code": [47029, "47029", 470290, 1], "ok": true});
    let mut data = raw.clone();
    secrets.redact_json(&mut data);
    assert_eq!(
        data,
        json!({"code": [null,"<redacted>",470290,1],"ok":true})
    );
    let mut projected = raw.clone();
    secrets.scrub_active_json(&mut projected);
    assert_eq!(data, projected);
    let tool = |name: &str, max| ToolDefinition {
        name: name.into(),
        description: String::new(),
        parameters: json!({"properties":{"size":{"type":"integer","maximum":max}}}),
    };
    let mut prompt = CompletionRequest {
        messages: vec![RequestMessage::assistant(
            String::new(),
            None,
            vec![ToolCall {
                name: "read".into(),
                id: "a".into(),
                arguments: json!({"pin":47029}),
            }],
        )],
        tools: vec![tool("read", 47029), tool("other", 50000)],
        ..Default::default()
    };
    request(&secrets, &mut prompt).unwrap();
    assert_eq!(prompt.tools, [tool("other", 50000)]);
    assert!(!format!("{prompt:?}").contains("47029"));
    assert!(vault.clear(&id));
    let mut ordinary = raw.clone();
    secrets.redact_json(&mut ordinary);
    assert_eq!(ordinary, raw);
}

#[test]
fn secret_tool_names_are_omitted_from_offers_but_stop_paired_history_replay() {
    let (_vault, secrets) = fixture();
    let tool = |name: &str| ToolDefinition {
        name: name.into(),
        description: String::new(),
        parameters: json!({}),
    };
    let mut prompt = CompletionRequest {
        tools: vec![tool("a-fixture-key"), tool("fixture-key"), tool("read")],
        ..Default::default()
    };
    request(&secrets, &mut prompt).unwrap();
    assert_eq!(prompt.tools, [tool("read")]);
    prompt.messages = vec![
        RequestMessage::assistant(
            String::new(),
            None,
            vec![ToolCall {
                name: "a-fixture-key".into(),
                id: "a".into(),
                arguments: json!({}),
            }],
        ),
        RequestMessage::tool("a", "result"),
    ];
    let reason = request(&secrets, &mut prompt).unwrap_err();
    assert!(!reason.contains("fixture-key"));
    assert!(reason.contains("tool name"));
}

#[test]
fn secret_request_scrubs_previous_turns_and_tool_schemas() {
    let (_vault, secrets) = fixture();
    let mut prompt = CompletionRequest {
        messages: vec![
            RequestMessage::system("fixture-key"),
            RequestMessage::user("fixture-key"),
            RequestMessage::assistant(
                "fixture-key",
                Some("fixture-key".into()),
                vec![ToolCall {
                    name: "read".into(),
                    id: "a".into(),
                    arguments: json!({"path":"fixture-key"}),
                }],
            ),
            RequestMessage::tool("a", "fixture-key"),
        ],
        tools: vec![ToolDefinition {
            name: "read".into(),
            description: "fixture-key".into(),
            parameters: json!({"fixture-key":["fixture-key"]}),
        }],
        ..Default::default()
    };
    request(&secrets, &mut prompt).unwrap();
    assert!(!format!("{prompt:?}").contains("fixture-key"));
    assert_eq!(
        prompt.tools[0].parameters,
        json!({"<redacted>":["<redacted>"]})
    );
    assert_eq!(
        prompt.messages[2].chat_assistant().unwrap().text,
        "<redacted>"
    );
}

fn answer() -> AssistantResponse {
    AssistantResponse {
        text: "fixture-key".into(),
        thinking: "fixture-key".into(),
        tool_calls: vec![],
        parts: vec![],
        refusal: None,
        usage: Default::default(),
        finish_reason: FinishReason::Stop,
    }
}

#[test]
fn secret_split_response_drops_replay_and_never_unseals_reasoning() {
    let (_vault, secrets) = fixture();
    let mut value = answer();
    let mut seal = ReasoningSeal::unreadable();
    seal.payload = "provider".into();
    value.parts = vec![
        AssistantPart::Thinking {
            text: value.thinking.clone(),
            seal: Some(Box::new(seal)),
        },
        AssistantPart::Text {
            text: "fixture-".into(),
            item: ItemTag {
                id: None,
                phase: None,
                replay: Some(Box::new(ItemReplay {
                    endpoint: "endpoint".into(),
                    model: "model".into(),
                    raw: r#""fixture-\u006bey""#.into(),
                })),
            }
            .boxed(),
        },
        AssistantPart::text("key"),
    ];
    response(&secrets, &mut value).unwrap();
    assert_eq!(value.text, "<redacted><redacted>");
    assert_eq!(value.thinking, "<redacted>");
    let message = assistant_message(value, "test".into()).unwrap();
    assert!(
        matches!(&message.content[0], ContentBlock::Thinking { seal: Some(s), .. } if s.payload.is_empty())
    );
    assert!(matches!(
        &message.content[1],
        ContentBlock::Text { item: None, .. }
    ));
    assert!(
        !serde_json::to_string(&message)
            .unwrap()
            .contains("fixture-")
    );
}

#[test]
fn secret_response_never_executes_rewritten_arguments_or_hides_mismatches() {
    let (_vault, secrets) = fixture();
    let mut value = answer();
    value.parts = vec![
        AssistantPart::text("<redacted>"),
        AssistantPart::thinking("<redacted>"),
    ];
    assert!(response(&secrets, &mut value).is_err());
    value.parts.clear();
    value.finish_reason = FinishReason::ToolCalls;
    value.tool_calls.push(ToolCall {
        name: "read".into(),
        id: "call".into(),
        arguments: json!({"args":[{"fixture-key":true}]}),
    });
    assert!(response(&secrets, &mut value).is_err());
}

#[test]
fn secret_cutoff_withholds_partial_json_and_filters_diagnostics() {
    let (_vault, secrets) = fixture();
    let mut value = PartialResponse {
        text: "safe fixture-".into(),
        thinking: "fixture-key".into(),
        tool_calls: vec![PartialToolCall {
            id: "fixture-key".into(),
            name: "read".into(),
            arguments: r#"{"a":"fixture-\u006b"#.into(),
            ..Default::default()
        }],
        finish_reason: Some(FinishReason::Other("fixture-key".into())),
        ..Default::default()
    };
    partial(&secrets, &mut value);
    assert_eq!(value.text, "safe <redacted>");
    assert!(!format!("{value:?}").contains("fixture-"));
    let mut failure = ModelError::new(ErrorKind::Transport, "bad fixture-key");
    failure.provider_code = Some("fixture-key".into());
    error(&secrets, &mut failure);
    assert_eq!(failure.kind, ErrorKind::Transport);
    assert!(!format!("{failure:?}").contains("fixture-key"));
}

#[test]
fn secret_artifacts_filter_before_blob_storage_and_refuse_unsafe_payloads() {
    let (vault, secrets) = fixture();
    let store = Arc::new(BlobStore::in_memory());
    let artifacts = StoredArtifacts(store.clone()).for_chat(Some(&Arc::new(secrets)));
    assert!(artifacts.is_ephemeral());
    let mut input = std::io::Cursor::new(b"safe fixture-").chain(&b"key"[..]);
    let saved = artifacts
        .store("application/octet-stream", &mut input, 100)
        .unwrap();
    assert_eq!(
        store.read_range(&saved, 0, 100).unwrap(),
        b"safe <redacted>"
    );
    assert!(
        artifacts
            .store("application/octet-stream", &mut &b"\xff"[..], 1)
            .is_err()
    );
    assert!(artifacts.store("text/plain", &mut &b"123"[..], 2).is_err());
    drop(vault);
    assert!(
        artifacts
            .store("text/plain", &mut &b"fixture-key"[..], 100)
            .is_err()
    );
}

// Exercise the real native range, preview and publication paths. Only the
// synthetic source and the filtered capture live in this in-memory store.
async fn read_capture(
    secrets: &Arc<SecretRedactor>,
    source: &str,
    mut args: serde_json::Value,
    limit: u64,
) -> (String, Option<String>) {
    use quip_tools::{
        Cancellation, NativeTools, ObserverFuture, ProcessObserver, ToolContext, ToolLimits,
    };
    struct NoProcess;
    impl ProcessObserver for NoProcess {
        fn spawned(&self, _: quip_types::ProcessIdentity) -> ObserverFuture<'_> {
            panic!("reading a blob does not spawn a process")
        }
    }

    let blobs = Arc::new(BlobStore::in_memory());
    args["blob"] = json!(
        blobs
            .put(source.as_bytes(), "text/plain", source.len() as u64)
            .unwrap()
    );
    let context = ToolContext {
        cwd: std::env::current_dir().unwrap(),
        shell: "/unused".into(),
        exec_helper: "/unused".into(),
        environment: vec![],
        limits: ToolLimits {
            max_inline_bytes: 128,
            max_artifact_bytes: limit,
            ..ToolLimits::default()
        },
        artifacts: StoredArtifacts(blobs.clone()).for_chat(Some(secrets)),
        process_observer: Arc::new(NoProcess),
        jobs: None,
    };
    let mut result = NativeTools::new()
        .execute("read", args, &context, Cancellation::new())
        .await
        .unwrap();
    secrets.redact_tool(&mut result.content, &mut result.structured_content);
    let ContentBlock::Text { text, .. } = result.content.remove(0) else {
        panic!("missing preview")
    };
    let stored = result.full_output.map(|blob| {
        assert_eq!(blob.media_type, "application/octet-stream");
        String::from_utf8(blobs.read_range(&blob, 0, limit as usize).unwrap()).unwrap()
    });
    (text, stored)
}

#[tokio::test]
async fn secret_capture_ranges_protect_both_edges_and_interior_fragments() {
    let (vault, secrets) = fixture();
    let secrets = Arc::new(secrets);
    let multiline = "alpha\nmiddle\nomega";
    vault
        .insert_bytes(
            Reference::new(CommandId::new(), NonZeroU64::MIN),
            multiline.as_bytes(),
        )
        .unwrap();
    for offset in 1..=3 {
        let range = json!({"offset": offset, "limit": 1});
        assert_eq!(
            read_capture(&secrets, multiline, range, 512).await,
            ("<redacted>".into(), None)
        );
    }
    let range = json!({"byte_offset": 2, "byte_limit": 3});
    assert_eq!(
        read_capture(&secrets, "fixture-key", range, 512).await,
        ("<redacted>".into(), None)
    );

    let fill = "#".repeat(140);
    let input = format!("fixture-key{fill}fixture-key");
    let range = json!({"byte_offset": 8, "byte_limit": 3 + fill.len() + 8});
    assert_eq!(
        read_capture(&secrets, &input, range, 512).await,
        (
            format!("<redacted>{}", "#".repeat(125)),
            Some(format!("<redacted>{fill}<redacted>"))
        )
    );
}

#[tokio::test]
async fn secret_capture_preview_and_stored_body_have_independent_edges() {
    let (vault, secrets) = fixture();
    let secrets = Arc::new(secrets);
    // The preview ends inside a value. Both ends of the complete body
    // resemble fragments, but neither is cut.
    let fill = "#".repeat(128 - "keyfixture-".len());
    let input = format!("key{fill}fixture-key fixture-");
    assert_eq!(
        read_capture(&secrets, &input, json!({}), 512).await,
        (
            format!("key{fill}<redacted>"),
            Some(format!("key{fill}<redacted> fixture-"))
        )
    );

    // The artifact limit itself can interrupt a value, even when every
    // captured byte fits in the preview.
    vault
        .insert_bytes(
            Reference::new(CommandId::new(), NonZeroU64::MIN),
            b"other-fixture-value",
        )
        .unwrap();
    let fill = "#".repeat(128 - "other-fixture-".len());
    let input = format!("{fill}other-fixture-value");
    let safe = format!("{fill}<redacted>");
    assert_eq!(
        read_capture(&secrets, &input, json!({}), 128).await,
        (safe.clone(), Some(safe))
    );
}

#[tokio::test]
async fn secret_capture_empty_binding_preserves_raw_ranges_and_binary_output() {
    let vault = Vault::default();
    let secrets = Arc::new(SecretRedactor::default().with_active(vault.filter()));
    let input = format!("fixture-key{}fixture-key", "#".repeat(140));
    let range = json!({"byte_offset": 8, "byte_limit": 151});
    assert_eq!(
        read_capture(&secrets, &input, range, 512).await,
        (input[8..136].into(), Some(input[8..159].into()))
    );
    let blobs = Arc::new(BlobStore::in_memory());
    let artifacts = StoredArtifacts(blobs.clone()).for_chat(Some(&secrets));
    let edges = CaptureEdges {
        cut_start: true,
        cut_end: true,
    };
    let raw = b"\x80fixture-\xc3";
    let saved = artifacts
        .store_capture(&mut &raw[..], raw.len() as u64, edges)
        .unwrap();
    assert_eq!(blobs.read_range(&saved, 0, raw.len()).unwrap(), raw);
    vault
        .insert_bytes(
            Reference::new(CommandId::new(), NonZeroU64::MIN),
            b"fixture-key",
        )
        .unwrap();
    assert!(
        artifacts
            .store_capture(&mut &raw[..], raw.len() as u64, edges)
            .is_err()
    );
}

#[test]
fn secret_registration_after_binding_protects_capture_and_stays_closed_on_revocation() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = Arc::new(BlobStore::open(dir.path().join("blobs")).unwrap());
    let vault = Vault::default();
    let secrets = Arc::new(SecretRedactor::default().with_active(vault.filter()));
    let sink = StoredArtifacts(store.clone()).for_chat(Some(&secrets));
    assert!(!sink.is_ephemeral());
    let key = Reference::new(CommandId::new(), NonZeroU64::MIN);
    vault.insert_bytes(key.clone(), b"fixture-key").unwrap();
    assert!(sink.is_ephemeral());
    let saved = sink
        .store("text/plain", &mut &b"ready fixture-key"[..], 50)
        .unwrap();
    assert_eq!(
        store.read_range(&saved, 0, 50).unwrap(),
        b"ready <redacted>"
    );
    assert!(vault.clear(&key));
    assert!(sink.is_ephemeral());
    assert!(
        sink.store("text/plain", &mut &b"fixture-key"[..], 50)
            .is_err()
    );
    vault
        .insert_bytes(Reference::new(CommandId::new(), NonZeroU64::MIN), b"other")
        .unwrap();
    assert!(
        sink.store("text/plain", &mut &b"fixture-key"[..], 50)
            .is_err()
    );
}

#[test]
fn secret_registration_during_a_blocking_read_aborts_publication() {
    struct Entry<'a>(&'a Vault<Reference>, bool);
    impl Read for Entry<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.1 {
                return Ok(0);
            }
            self.1 = true;
            self.0
                .insert_bytes(
                    Reference::new(CommandId::new(), NonZeroU64::MIN),
                    b"fixture-key",
                )
                .unwrap();
            (&b"fixture-key"[..]).read(buf)
        }
    }
    let vault = Vault::default();
    let secrets = Arc::new(SecretRedactor::default().with_active(vault.filter()));
    let artifacts = StoredArtifacts(Arc::new(BlobStore::in_memory())).for_chat(Some(&secrets));
    assert!(
        artifacts
            .store("text/plain", &mut Entry(&vault, false), 20)
            .is_err()
    );
}

#[test]
fn secret_guard_detects_a_revocation_while_another_value_survives() {
    let (vault, secrets) = fixture();
    let guard = Protection::new(&Arc::new(secrets));
    let key = Reference::new(CommandId::new(), NonZeroU64::MIN);
    assert!(!vault.clear(&key));
    vault.insert_bytes(key.clone(), b"new-value").unwrap();
    assert!(guard.private());
    assert!(!guard.lost());

    assert!(vault.clear(&key));
    assert!(guard.lost());
    assert!(guard.private());
    let next = guard.restart();
    assert!(next.private());
    assert!(!next.lost());
    assert!(guard.lost());
}

#[test]
fn secret_guard_detects_registration_and_clear_between_observations() {
    let vault = Vault::default();
    let secrets = Arc::new(SecretRedactor::default().with_active(vault.filter()));
    let guard = Protection::new(&secrets);
    assert!(!guard.private());
    let key = Reference::new(CommandId::new(), NonZeroU64::MIN);
    vault.insert_bytes(key.clone(), b"first").unwrap();
    let during = Protection::new(&secrets);
    assert!(vault.clear(&key));
    assert!(guard.private());
    assert!(guard.lost());
    let next = guard.restart();
    assert!(!next.private());

    vault.insert_bytes(key, b"replacement").unwrap();
    assert!(during.lost());
    assert!(guard.lost());
    assert!(next.private());
    assert!(!next.lost());
}

#[test]
fn secret_guard_distinguishes_a_dropped_empty_vault_from_no_binding() {
    let vault = Vault::default();
    let secrets = Arc::new(SecretRedactor::default().with_active(vault.filter()));
    let guard = Protection::new(&secrets);
    assert!(!guard.private());
    drop(vault);
    assert!(guard.lost());
    assert!(guard.restart().lost());
    let ordinary = Protection::new(&Arc::new(SecretRedactor::default()));
    assert!(!ordinary.private());
    assert!(!ordinary.lost());
}

#[test]
fn secret_replacement_during_a_private_read_aborts_publication() {
    struct Replace<'a>(&'a Vault<Reference>, Option<Reference>);
    impl Read for Replace<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some(key) = self.1.take() else {
                return Ok(0);
            };
            assert!(self.0.clear(&key));
            self.0.insert_bytes(key, b"replacement").unwrap();
            (&b"first"[..]).read(buf)
        }
    }
    let (vault, secrets) = fixture();
    let key = Reference::new(CommandId::new(), NonZeroU64::MIN);
    vault.insert_bytes(key.clone(), b"first").unwrap();
    let sink = StoredArtifacts(Arc::new(BlobStore::in_memory())).for_chat(Some(&Arc::new(secrets)));
    let mut input = Replace(&vault, Some(key));
    assert!(sink.store("text/plain", &mut input, 100).is_err());
    assert!(input.1.is_none());
}
