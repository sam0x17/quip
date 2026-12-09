use super::*;
use quip_agent::{
    compaction::{self, CompactionReason},
    executor::fixed_costs,
};
use quip_models::vision::ImageTokenProfile;

/// Large enough to dominate the old byte-length charge, small enough for the
/// 4 MiB prompt attachment limit.
const IMAGE_BYTES: usize = 3 * 1024 * 1024 + 512 * 1024;

/// A PNG whose IHDR declares the given size, padded with a filler IDAT chunk.
/// The fake provider never decodes pixels.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(&13_u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
    let filler = IMAGE_BYTES - bytes.len() - 12;
    bytes.extend_from_slice(&(filler as u32).to_be_bytes());
    bytes.extend_from_slice(b"IDAT");
    bytes.extend((0..filler).map(|index| (index % 251) as u8));
    bytes.extend_from_slice(&[0; 4]);
    bytes
}

/// A JPEG with a large EXIF segment before a 4000 x 3000 baseline frame header.
fn jpeg_4000x3000() -> Vec<u8> {
    let mut bytes = vec![0xff, 0xd8, 0xff, 0xe1];
    let exif = 60_000_u16;
    bytes.extend_from_slice(&exif.to_be_bytes());
    bytes.extend_from_slice(b"Exif\0\0");
    bytes.resize(bytes.len() + usize::from(exif) - 8, 0);
    bytes.extend_from_slice(&[0xff, 0xc0, 0, 17, 8]);
    bytes.extend_from_slice(&3000_u16.to_be_bytes());
    bytes.extend_from_slice(&4000_u16.to_be_bytes());
    bytes.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
    bytes.resize(IMAGE_BYTES, 0x5a);
    bytes
}

/// Bytes labelled as PNG whose header names no readable size.
fn unreadable_png() -> Vec<u8> {
    let mut bytes = png(1920, 1080);
    bytes[12..16].copy_from_slice(b"tEXt");
    bytes
}

fn store(fixture: &Fixture, bytes: &[u8], media_type: &str) -> BlobRef {
    fixture
        .executor
        .blobs
        .put(bytes, media_type, MAX_UPLOAD_IMAGE_BYTES as u64)
        .unwrap()
}

fn user_image(text: &str, source: BlobRef) -> NodePayload {
    let mut message = Message::text(Role::User, text);
    message.content.push(ContentBlock::Image { source });
    NodePayload::Message(message)
}

fn tool_image(call_id: &str, source: BlobRef) -> Message {
    let mut message = Message::text(Role::Tool, "Captured the requested screenshot.");
    message.content.push(ContentBlock::Image { source });
    message.tool_call_id = Some(call_id.into());
    message
}

fn queue_image(fixture: &Fixture, label: &str, source: BlobRef) {
    let mut store = fixture.journal.store.lock().unwrap();
    store
        .execute(
            &CommandRequest::new(Command::QueueInput {
                session_id: fixture.run.session_id,
                branch_id: fixture.run.branch_id,
                lease: fixture.run.lease(),
                input: QueuedInput {
                    id: NodeId::new(),
                    kind: QueuedInputKind::FollowUp,
                    text: format!("Compare {label} with the first result."),
                    expanded: None,
                    attachments: vec![InputAttachment {
                        label: label.into(),
                        source,
                    }],
                },
            }),
            1_000,
        )
        .unwrap();
}

fn offline() -> EndpointConfig {
    EndpointConfig::new("http://127.0.0.1:9/v1/chat/completions").unwrap()
}

fn with_images(fixture: &mut Fixture, endpoint: EndpointConfig, images: ImageTokenProfile) {
    let mut profile = ProviderProfile::qwen_omlx("fixture-qwen");
    profile.image_tokens = images;
    fixture.executor.provider =
        OpenAiProvider::new(endpoint, profile, StreamLimits::default()).unwrap();
}

fn sent_images(request: &Value) -> Vec<usize> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter_map(|part| part["image_url"]["url"].as_str())
        .map(str::len)
        .collect()
}

#[test]
fn fixed_costs_charge_vision_tokens_for_prompt_tool_and_queued_images() {
    let fixture = Fixture::new(offline());
    let screen = store(&fixture, &png(1920, 1080), "image/png");
    let photo = store(&fixture, &jpeg_4000x3000(), "image/jpeg");
    let opaque = store(&fixture, &unreadable_png(), "image/png");
    let missing = BlobRef {
        sha256: "ab".repeat(32),
        byte_length: IMAGE_BYTES as u64,
        media_type: "image/webp".into(),
    };
    fixture.append(user_image("What is on my screen?", screen.clone()));
    fixture.append(NodePayload::Message(call_message(
        "shot-1",
        "read",
        json!({"path":"photo.jpg"}),
    )));
    let mut result = tool_image("shot-1", photo.clone());
    result.content.push(ContentBlock::Image {
        source: opaque.clone(),
    });
    fixture.append(NodePayload::Message(result));
    fixture.append(NodePayload::Message(Message::text(
        Role::Assistant,
        "The photo shows a desk.",
    )));
    // The same screenshot arrives again as a queued attachment.
    queue_image(&fixture, "screen.png", screen.clone());
    let advanced = fixture
        .journal
        .store
        .lock()
        .unwrap()
        .advance_input(fixture.run.lease(), true, 1_001)
        .unwrap();
    assert!(matches!(advanced, quip_store::InputAdvance::Appended));
    fixture.append(user_image("And this one?", missing));

    let projection = project_native(&fixture.history()).unwrap();
    let queued = projection.messages.iter().rev().nth(1).unwrap();
    assert!(
        queued
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { source } if *source == screen))
    );
    let stored = projection
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Image { source } => Some(source.byte_length),
            _ => None,
        })
        .sum::<u64>();
    assert_eq!(stored, 5 * IMAGE_BYTES as u64);
    let blobs = &fixture.executor.blobs;
    // 1920 x 1080 costs 2,042 tokens on every backend. oMLX thumbnails the
    // 4000 x 3000 photo to 2048 x 1536, or 3,074 tokens; an unmanaged backend
    // may keep 4000 x 3008, or 11,752 tokens. The unreadable and missing
    // images cost the profile's largest single image.
    for (images, expected) in [
        (
            ImageTokenProfile::Qwen4Omlx,
            2_042 + 3_074 + 4_098 + 2_042 + 4_098,
        ),
        (
            ImageTokenProfile::Qwen4LlamaCpp,
            2_042 + 2_069 + 2_118 + 2_042 + 2_118,
        ),
        (
            ImageTokenProfile::Qwen4Conservative,
            2_042 + 11_752 + 16_386 + 2_042 + 16_386,
        ),
    ] {
        let fixed = fixed_costs(&projection, blobs, images);
        assert_eq!(fixed.images, expected, "{images:?}");
    }
}

#[test]
fn a_multi_mebibyte_image_fits_both_one_million_and_32k_token_contexts() {
    for (name, bytes) in [
        ("1920 x 1080 PNG", png(1920, 1080)),
        ("4000 x 3000 JPEG", jpeg_4000x3000()),
        ("unreadable PNG", unreadable_png()),
    ] {
        let fixture = Fixture::new(offline());
        let media_type = if name.contains("JPEG") {
            "image/jpeg"
        } else {
            "image/png"
        };
        let source = store(&fixture, &bytes, media_type);
        fixture.append(user_image("Describe this image.", source));
        let history = fixture.history();
        let revision = fixture
            .journal
            .store
            .lock()
            .unwrap()
            .get_branch(fixture.run.branch_id)
            .unwrap()
            .context_revision;
        let projection = project_native(&history).unwrap();
        for images in [
            ImageTokenProfile::Qwen4Omlx,
            ImageTokenProfile::Qwen4LlamaCpp,
            ImageTokenProfile::Qwen4Conservative,
        ] {
            let fixed = fixed_costs(&projection, &fixture.executor.blobs, images);
            assert!(fixed.images <= images.unknown_image_tokens(), "{name}");
            assert!(fixed.images < 20_000, "{name} {images:?}");
            for policy in [
                CompactionPolicy::mac_qwen(),
                CompactionPolicy::for_capacity(32_768, 4_096).unwrap(),
            ] {
                let input = compaction::estimate_messages_for_context(&projection.messages, true)
                    .tokens
                    .saturating_add(fixed.total());
                assert!(
                    input <= policy.trigger_tokens(),
                    "{name} {images:?} needs {input} of {} tokens",
                    policy.context_window
                );
                assert!(
                    compaction::plan_compaction(
                        &projection,
                        revision,
                        policy,
                        fixed,
                        CompactionReason::Threshold,
                    )
                    .unwrap()
                    .is_none(),
                    "{name} {images:?} must not compact at {} tokens",
                    policy.context_window
                );
            }
        }
    }
}

#[tokio::test]
async fn image_prompts_dispatch_on_small_and_large_contexts() {
    for (policy, images, bytes) in [
        (
            CompactionPolicy::mac_qwen(),
            ImageTokenProfile::Qwen4Omlx,
            png(1920, 1080),
        ),
        (
            CompactionPolicy::for_capacity(32_768, 4_096).unwrap(),
            ImageTokenProfile::Qwen4Omlx,
            png(4000, 3000),
        ),
        (
            CompactionPolicy::for_capacity(32_768, 4_096).unwrap(),
            ImageTokenProfile::Qwen4Conservative,
            unreadable_png(),
        ),
    ] {
        let server = FakeServer::start(vec![answer("The screenshot shows a terminal.")]).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        fixture.executor.policy = policy;
        with_images(&mut fixture, server.endpoint.clone(), images);
        let source = store(&fixture, &bytes, "image/png");
        fixture.append(user_image("What does this screenshot show?", source));
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            matches!(outcome, TurnOutcome::Completed),
            "{images:?} at {} tokens: {outcome:?}",
            policy.context_window
        );
        assert!(
            !fixture
                .history()
                .iter()
                .any(|node| matches!(node.payload, NodePayload::Compaction { .. })),
            "a single image must not force compaction"
        );
        let requests = server.finish().await;
        assert_eq!(requests.len(), 1);
        let sent = sent_images(&requests[0]);
        assert_eq!(sent.len(), 1);
        assert!(sent[0] > IMAGE_BYTES, "the full image must be sent");
    }
}

#[tokio::test]
async fn queued_image_attachments_dispatch_in_the_next_request() {
    let server = FakeServer::start(vec![
        answer("The first answer."),
        answer("The attached screenshot matches."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.policy = CompactionPolicy::for_capacity(32_768, 4_096).unwrap();
    let source = store(&fixture, &png(2880, 1800), "image/png");
    queue_image(&fixture, "screen.png", source.clone());
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    assert!(fixture.history().iter().any(|node| matches!(
        &node.payload,
        NodePayload::Message(message) if message.role == Role::User
            && message.content.contains(&ContentBlock::Image { source: source.clone() })
    )));
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    assert!(sent_images(&requests[0]).is_empty());
    assert_eq!(sent_images(&requests[1]).len(), 1);
}

#[tokio::test]
async fn tool_result_images_dispatch_with_the_follow_up_request() {
    let server = FakeServer::start(vec![answer("The photo shows a desk.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.policy = CompactionPolicy::for_capacity(32_768, 4_096).unwrap();
    let source = store(&fixture, &jpeg_4000x3000(), "image/jpeg");
    fixture.append(NodePayload::Message(call_message(
        "photo-1",
        "read",
        json!({"path":"photo.jpg"}),
    )));
    fixture.append(NodePayload::Message(tool_image("photo-1", source)));
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(sent_images(&requests[0]).len(), 1);
}
