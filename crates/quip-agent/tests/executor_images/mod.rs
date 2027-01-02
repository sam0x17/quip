use super::*;
use quip_agent::{
    compaction::{self, CompactionReason},
    context::LocalEstimator,
    executor::{ImageSizes, blocked_image_costs, context_costs},
};
use quip_models::vision::ImageTokenProfile;

/// Large enough to dominate the old byte-length charge, small enough for the
/// 4 MiB prompt attachment limit.
const IMAGE_BYTES: usize = 3 * 1024 * 1024 + 512 * 1024;

/// A PNG whose IHDR declares the given size, padded with a filler IDAT chunk.
/// The fake provider never decodes pixels.
fn png(width: u32, height: u32) -> Vec<u8> {
    png_file(width, height, IMAGE_BYTES, 0)
}

/// A PNG of `total` bytes. `seed` makes otherwise identical files distinct.
fn png_file(width: u32, height: u32, total: usize, seed: usize) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(&13_u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
    let filler = total - bytes.len() - 12;
    bytes.extend_from_slice(&(filler as u32).to_be_bytes());
    bytes.extend_from_slice(b"IDAT");
    bytes.extend((0..filler).map(|index| ((index + seed) % 251) as u8));
    bytes.extend_from_slice(&[0; 4]);
    bytes
}

/// A distinct 1 KiB file declaring a 1920 x 1080 screenshot (2,042 tokens).
pub(super) fn screenshot(fixture: &Fixture, seed: usize) -> BlobRef {
    store(fixture, &png_file(1920, 1080, 1024, seed), "image/png")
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

pub(super) fn user_image(text: &str, source: BlobRef) -> NodePayload {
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
    queue_input(
        fixture,
        &format!("Compare {label} with the first result."),
        vec![(label.into(), source)],
    );
}

/// Queue a follow-up that names each attachment after `text`. The executor
/// appends it after the current final answer.
fn queue_turn(fixture: &Fixture, text: &str, attachments: Vec<(String, BlobRef)>) {
    let mut text = text.to_owned();
    for (label, _) in &attachments {
        text.push(' ');
        text.push_str(label);
    }
    queue_input(fixture, &text, attachments);
}

fn queue_input(fixture: &Fixture, text: &str, attachments: Vec<(String, BlobRef)>) {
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
                    text: text.into(),
                    expanded: None,
                    attachments: attachments
                        .into_iter()
                        .map(|(label, source)| InputAttachment { label, source })
                        .collect(),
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
    fixture.executor.provider = OpenAiProvider::new(endpoint, profile, StreamLimits::default())
        .unwrap()
        .into();
}

pub(super) fn sent_images(request: &Value) -> Vec<usize> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(message_images)
        .collect()
}

fn message_images(message: &Value) -> Vec<usize> {
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["image_url"]["url"].as_str())
        .map(str::len)
        .collect()
}

fn message_text(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect(),
        _ => String::new(),
    }
}

/// Summary requests turn reasoning off and declare no tools.
fn is_summary(request: &Value) -> bool {
    request["reasoning_effort"] == "off" && request.get("tools").is_none()
}

fn is_count(request: &Value) -> bool {
    request.get("add_generation_prompt").is_some()
}

/// Answers every request until finished: token counts get `count`, summary
/// requests a short summary, and generation requests a short answer.
struct ScriptedServer {
    endpoint: EndpointConfig,
    requests: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}

impl ScriptedServer {
    async fn start(count: Option<u64>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut endpoint =
            EndpointConfig::new(&format!("http://{address}/v1/chat/completions")).unwrap();
        if count.is_some() {
            endpoint = endpoint
                .with_tokenizer_endpoint(&format!("http://{address}/tokenize"))
                .unwrap();
        }
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (mut stream, request) = read_request(stream).await;
                let (content_type, bytes) = if is_count(&request) {
                    let tokens = count.expect("counting was not configured");
                    let body = json!({"count": tokens, "tokens": vec![1; tokens as usize]});
                    ("application/json", body.to_string().into_bytes())
                } else if is_summary(&request) {
                    (
                        "text/event-stream",
                        answer("Earlier turns compared screenshots.").bytes,
                    )
                } else {
                    ("text/event-stream", answer("The screenshot matches.").bytes)
                };
                recorded.lock().unwrap().push(request);
                stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).as_bytes()).await.unwrap();
                stream.write_all(&bytes).await.unwrap();
            }
        });
        Self {
            endpoint,
            requests,
            task,
        }
    }

    fn finish(self) -> Vec<Value> {
        self.task.abort();
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

async fn run(fixture: &Fixture) -> TurnOutcome {
    tokio::time::timeout(
        Duration::from_secs(30),
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .unwrap()
    .unwrap()
}

fn compactions(fixture: &Fixture) -> usize {
    fixture
        .history()
        .iter()
        .filter(|node| matches!(node.payload, NodePayload::Compaction { .. }))
        .count()
}

#[test]
fn context_costs_charge_vision_tokens_to_prompt_tool_and_queued_image_messages() {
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
    let images_at = |kinds: &[(usize, u64)]| {
        let mut expected = vec![0; projection.messages.len()];
        for &(index, tokens) in kinds {
            expected[index] = tokens;
        }
        expected
    };
    // Messages: the fixture prompt, the screenshot prompt, the tool call, the
    // tool result with two images, the answer, the queued screenshot, and the
    // prompt whose blob is missing.
    assert_eq!(projection.messages.len(), 7);
    let mut sizes = ImageSizes::default();
    for (images, expected) in [
        (
            ImageTokenProfile::Qwen4Omlx,
            images_at(&[(1, 2_042), (3, 3_074 + 4_098), (5, 2_042), (6, 4_098)]),
        ),
        (
            ImageTokenProfile::Qwen4LlamaCpp,
            images_at(&[(1, 2_042), (3, 2_069 + 2_118), (5, 2_042), (6, 2_118)]),
        ),
        (
            ImageTokenProfile::Qwen4Conservative,
            images_at(&[(1, 2_042), (3, 11_752 + 16_386), (5, 2_042), (6, 16_386)]),
        ),
    ] {
        let costs = context_costs(
            &projection,
            blobs,
            images,
            &LocalEstimator::REPLAY,
            &mut sizes,
        );
        assert_eq!(costs.message_images, expected, "{images:?}");
        assert_eq!(costs.fixed.images, 0, "images belong to their messages");
        assert_eq!(
            costs.total(),
            costs.fixed.total() + expected.iter().sum::<u64>()
        );
    }
    // Each size is read once per run: later requests reuse it even if the
    // blob became unreadable, while a fresh run falls back to the bound.
    std::fs::remove_file(fixture.root.path().join("blobs").join(&screen.sha256)).unwrap();
    let cached = context_costs(
        &projection,
        blobs,
        ImageTokenProfile::Qwen4Omlx,
        &LocalEstimator::REPLAY,
        &mut sizes,
    );
    assert_eq!(cached.message_images[1], 2_042);
    let fresh = context_costs(
        &projection,
        blobs,
        ImageTokenProfile::Qwen4Omlx,
        &LocalEstimator::REPLAY,
        &mut ImageSizes::default(),
    );
    assert_eq!(fresh.message_images[1], 4_098);
    let text = project_native(&fixture.history()[..2]).unwrap();
    assert_eq!(
        context_costs(
            &text,
            blobs,
            ImageTokenProfile::Qwen4Omlx,
            &LocalEstimator::REPLAY,
            &mut sizes
        )
        .message_images,
        [0]
    );
}

#[test]
fn blocked_image_costs_charge_each_placeholder_as_its_text() {
    let fixture = Fixture::new(offline());
    let screen = store(&fixture, &png(1920, 1080), "image/png");
    // Never stored: blocked costs read no image.
    let missing = BlobRef {
        sha256: "ab".repeat(32),
        byte_length: IMAGE_BYTES as u64,
        media_type: "image/webp".into(),
    };
    let mut prompt = Message::text(Role::User, "Compare these.");
    prompt.content.extend([
        ContentBlock::Image {
            source: screen.clone(),
        },
        ContentBlock::Image {
            source: missing.clone(),
        },
        ContentBlock::text("And this one:"),
        ContentBlock::Image {
            source: missing.clone(),
        },
    ]);
    fixture.append(NodePayload::Message(prompt));
    fixture.append(NodePayload::Message(call_message(
        "shot-1",
        "read",
        json!({"path":"photo.png"}),
    )));
    let mut result = tool_image("shot-1", screen.clone());
    result.content.push(ContentBlock::Image { source: missing });
    fixture.append(NodePayload::Message(result));
    let projection = project_native(&fixture.history()).unwrap();
    // The fixture prompt, the image prompt, the call and its result.
    assert_eq!(projection.messages.len(), 4);

    let placeholder = compaction::estimate_text(quip_agent::bridge::BLOCKED_IMAGE_TEXT).tokens;
    assert_eq!(placeholder, 30);
    let blocked = blocked_image_costs(&projection, &LocalEstimator::REPLAY);
    // Two runs of images in the prompt, one in the tool result.
    assert_eq!(blocked.message_images, [0, 2 * placeholder, 0, placeholder]);
    let shown = context_costs(
        &projection,
        &fixture.executor.blobs,
        ImageTokenProfile::Qwen4Omlx,
        &LocalEstimator::REPLAY,
        &mut ImageSizes::default(),
    );
    assert_eq!(blocked.fixed, shown.fixed);
    assert_eq!(
        shown.message_images,
        [0, 2_042 + 2 * 4_098, 0, 2_042 + 4_098]
    );
}

/// Twelve screenshots on a 32K context block a turn when they are sent. With
/// images blocked, the request carries one placeholder for them, is charged
/// that text, and runs without compaction. History keeps every image.
#[tokio::test]
async fn blocked_images_reach_the_model_as_one_placeholder_and_stay_in_history() {
    let server = ScriptedServer::start(None).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.policy = CompactionPolicy::for_capacity(32_768, 4_096).unwrap();
    fixture.executor.image_policy = Some(Arc::new(|| true));
    let attachments = (0..12)
        .map(|seed| (format!("shot-{seed}.png"), screenshot(&fixture, seed)))
        .collect();
    queue_turn(&fixture, "Compare", attachments);
    let outcome = run(&fixture).await;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    assert_eq!(compactions(&fixture), 0);
    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| sent_images(request).is_empty())
    );
    let newest = requests[1]["messages"].as_array().unwrap().last().unwrap();
    let parts = newest["content"].as_array().unwrap();
    assert_eq!(parts.len(), 2, "{newest}");
    assert!(
        parts[0]["text"]
            .as_str()
            .unwrap()
            .starts_with("Compare shot-0.png")
    );
    assert_eq!(parts[1]["text"], quip_agent::bridge::BLOCKED_IMAGE_TEXT);
    let history = fixture.history();
    let NodePayload::Message(prompt) = &history[history.len() - 2].payload else {
        panic!("the queued prompt must stay in history");
    };
    assert_eq!(
        prompt
            .content
            .iter()
            .filter(|block| matches!(block, ContentBlock::Image { .. }))
            .count(),
        12
    );
}

/// The executor reads the setting before each request, so a change made
/// while a turn runs applies to its next request.
#[tokio::test]
async fn a_changed_image_setting_applies_to_the_next_request_of_a_turn() {
    let server = FakeServer::start(vec![
        tool_reply("read-1", "read", json!({"path":"absent.txt"})),
        answer("The screenshot shows a terminal."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    // Block images once the first request has reached the server.
    let arrivals = server.http.arrivals();
    fixture.executor.image_policy = Some(Arc::new(move || *arrivals.borrow() > 0));
    let source = screenshot(&fixture, 0);
    fixture.append(user_image(
        "What does this screenshot show?",
        source.clone(),
    ));
    let outcome = run(&fixture).await;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(sent_images(&requests[0]).len(), 1);
    assert!(sent_images(&requests[1]).is_empty());
    let prompt = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message_text(message).starts_with("What does this"))
        .unwrap();
    assert_eq!(
        message_text(prompt),
        format!(
            "What does this screenshot show?{}",
            quip_agent::bridge::BLOCKED_IMAGE_TEXT
        )
    );
    assert!(fixture.history().iter().any(|node| matches!(
        &node.payload,
        NodePayload::Message(message)
            if message.content.contains(&ContentBlock::Image { source: source.clone() })
    )));
}

#[tokio::test]
async fn cascade_keeps_image_history_as_text_without_changing_the_chat_policy() {
    let server = FakeServer::start(vec![answer("Ready.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.provider = OpenAiProvider::new(
        server.endpoint.clone(),
        ProviderProfile::cascade_omlx("local-nemotron-cascade-3"),
        StreamLimits::default(),
    )
    .unwrap()
    .into();
    let source = screenshot(&fixture, 0);
    fixture.append(user_image("Keep this", source.clone()));
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    assert!(!fixture.executor.request_options.block_images);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    let messages = requests[0]["messages"].as_array().unwrap();
    assert!(messages.iter().any(|message| {
        message["content"] == format!("Keep this\n{}", quip_agent::bridge::BLOCKED_IMAGE_TEXT)
    }));
    assert!(!requests[0].to_string().contains("data:image/"));
    assert!(fixture.executor.blobs.open_reader(&source).is_ok());
}

/// Without an image policy, the request options decide, as for an embedder
/// or a daemon started without live settings.
#[tokio::test]
async fn request_options_block_images_without_an_image_policy() {
    let server = FakeServer::start(vec![answer("It shows a terminal.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    assert!(fixture.executor.image_policy.is_none());
    fixture.executor.request_options.block_images = true;
    let source = screenshot(&fixture, 0);
    fixture.append(user_image("What does this show?", source));
    let outcome = run(&fixture).await;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    let requests = server.finish().await;
    let [request] = &requests[..] else {
        panic!("one request: {requests:?}");
    };
    assert!(sent_images(request).is_empty());
    let prompt = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message_text(message).starts_with("What does this"))
        .unwrap();
    assert_eq!(
        message_text(prompt),
        format!(
            "What does this show?{}",
            quip_agent::bridge::BLOCKED_IMAGE_TEXT
        )
    );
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
            let costs = context_costs(
                &projection,
                &fixture.executor.blobs,
                images,
                &LocalEstimator::REPLAY,
                &mut ImageSizes::default(),
            );
            let image_tokens = costs.message_images.iter().sum::<u64>();
            assert!(image_tokens <= images.unknown_image_tokens(), "{name}");
            assert!(image_tokens < 20_000, "{name} {images:?}");
            for policy in [
                CompactionPolicy::mac_qwen(),
                CompactionPolicy::for_capacity(32_768, 4_096).unwrap(),
            ] {
                let input = compaction::estimate_messages_for_context(&projection.messages, true)
                    .tokens
                    .saturating_add(costs.total());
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
                        costs.clone(),
                        LocalEstimator::for_policy(policy),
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

async fn read_and_check_saved_chart(fixture: &Fixture, bytes: &[u8]) {
    let path = fixture.root.path().join("chart.png");
    std::fs::write(&path, bytes).unwrap();
    assert_eq!(run(fixture).await, TurnOutcome::Completed);
    std::fs::remove_file(path).unwrap();

    let history = fixture.history();
    let NodePayload::Message(result) = &history[history.len() - 2].payload else {
        panic!("the read result should precede the answer");
    };
    assert_eq!(result.role, Role::Tool);
    let ContentBlock::Image { source } = &result.content[0] else {
        panic!("the saved tool result must still have its image");
    };
    assert_eq!(source.media_type, "image/png");
    assert!(matches!(
        &result.content[1],
        ContentBlock::Resource { source: full, .. } if full == source
    ));
    assert_eq!(
        fixture
            .executor
            .blobs
            .read_range(source, 0, bytes.len())
            .unwrap(),
        bytes
    );
}

#[tokio::test]
async fn native_read_saves_a_chat_preview_independently_of_model_vision() {
    let bytes = png_file(960, 640, 1024, 0);
    let qwen = ProviderProfile::qwen_omlx("fixture-qwen");
    let text_only = ProviderProfile {
        supports_images: false,
        ..qwen.clone()
    };
    for (profile, blocked) in [
        (qwen.clone(), false),
        (qwen, true),
        (text_only, false),
        (
            ProviderProfile::cascade_omlx("local-nemotron-cascade-3"),
            false,
        ),
    ] {
        let server = FakeServer::start(vec![
            tool_reply("chart", "read", json!({"path":"chart.png"})),
            answer("I attached the chart."),
        ])
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let vision = profile.supports_images && !blocked;
        fixture.executor.provider =
            OpenAiProvider::new(server.endpoint.clone(), profile, StreamLimits::default())
                .unwrap()
                .into();
        fixture.executor.request_options.block_images = blocked;
        read_and_check_saved_chart(&fixture, &bytes).await;

        let requests = server.finish().await;
        assert_eq!(requests.len(), 2);
        let read = requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["function"]["name"] == "read")
            .unwrap();
        let hint = read["function"]["description"].as_str().unwrap();
        assert!(hint.contains("inline with path alone"));
        assert!(hint.contains("still saves the preview in chat"));
        assert_eq!(sent_images(&requests[1]).len(), usize::from(vision));
        let sent = requests[1]["messages"].to_string();
        assert!(sent.contains("Image preview saved in chat."));
        assert!(!sent.contains("Retrieve with the read tool"));
        if !vision {
            let messages = requests[1]["messages"].as_array().unwrap();
            assert!(messages.iter().any(|message| {
                message["role"] == "tool"
                    && message_text(message).contains(quip_agent::bridge::BLOCKED_IMAGE_TEXT)
            }));
        }
    }
}

#[tokio::test]
async fn responses_native_read_keeps_the_preview_and_respects_model_vision() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use quip_agent::bridge::BLOCKED_IMAGE_TEXT;

    let bytes = png_file(960, 640, 1024, 0);
    for images in [false, true] {
        let local = FakeServer::start(Vec::new()).await;
        let codex = FakeResponses::start().await;
        codex.push(responses::text_then_function_call(
            CODEX,
            "call_chart",
            "read",
            json!({"path":"chart.png"}),
        ));
        codex.push(responses::text(CODEX, "I attached the chart."));
        let mut fixture = Fixture::new(local.endpoint.clone());
        let settings = ResponsesSettings {
            images,
            ..ResponsesSettings::new(CODEX)
        };
        let router = codex_router_with_settings(&codex, settings);
        fixture.executor.inference_router = Some(Arc::new(router));
        read_and_check_saved_chart(&fixture, &bytes).await;
        assert!(!fixture.executor.request_options.block_images);
        assert!(local.finish().await.is_empty());

        let requests = codex.requests();
        assert_eq!(requests.len(), 2);
        let follow_up = requests[1].json();
        // Accepted calls get a durable ID. The result must match the
        // replayed read, even when the provider reuses a call ID.
        let input = follow_up["input"].as_array().unwrap();
        let call = input
            .iter()
            .find(|item| item["type"] == "function_call" && item["name"] == "read")
            .unwrap();
        let result = input
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .unwrap();
        assert!(call["call_id"].as_str().unwrap().starts_with("call_"));
        assert_eq!(result["call_id"], call["call_id"]);
        let output = &result["output"];
        assert!(output.to_string().contains("Image preview saved in chat."));
        assert!(!output.to_string().contains("Retrieve with the read tool"));
        if images {
            let image = output
                .as_array()
                .unwrap()
                .iter()
                .find(|part| part["type"] == "input_image")
                .unwrap();
            assert_eq!(
                image["image_url"],
                format!("data:image/png;base64,{}", STANDARD.encode(&bytes))
            );
            assert!(!output.to_string().contains(BLOCKED_IMAGE_TEXT));
        } else {
            let text = output.as_str().unwrap();
            assert_eq!(text.matches(BLOCKED_IMAGE_TEXT).count(), 1);
            assert!(!follow_up.to_string().contains("data:image/"));
        }
    }
}

#[tokio::test]
async fn a_generated_media_preview_reaches_the_next_vision_request() {
    let server = FakeServer::start(vec![answer("The image has arrived.")]).await;
    let fixture = Fixture::new(server.endpoint.clone());
    let source = screenshot(&fixture, 0);
    fixture.append(NodePayload::Message(call_message(
        "result-1",
        "mcp__media__media_result",
        json!({"job_id":"job"}),
    )));
    let mut message = Message::text(Role::Tool, "PNG saved on the daemon host");
    message.tool_call_id = Some("result-1".into());
    message.content.push(ContentBlock::Image { source });
    fixture.append(NodePayload::Message(message));
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(sent_images(&requests[0]).len(), 1);
    assert!(
        requests[0]
            .to_string()
            .contains("PNG saved on the daemon host")
    );
}

#[tokio::test]
async fn text_only_media_results_keep_the_path_and_the_saved_image() {
    let server = FakeServer::start(vec![answer("I attached the PNG.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.provider = OpenAiProvider::new(
        server.endpoint.clone(),
        ProviderProfile::cascade_omlx("local-nemotron-cascade-3"),
        StreamLimits::default(),
    )
    .unwrap()
    .into();
    let source = screenshot(&fixture, 0);
    fixture.append(NodePayload::Message(call_message(
        "result-1",
        "mcp__media__media_result",
        json!({"job_id":"job"}),
    )));
    let mut result = Message::text(Role::Tool, "Saved at /media/chart.png");
    result.tool_call_id = Some("result-1".into());
    result.content.push(ContentBlock::Image { source });
    let original = NodePayload::Message(result);
    fixture.append(original.clone());
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    assert!(
        fixture
            .history()
            .iter()
            .any(|node| node.payload == original)
    );
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    assert!(sent_images(&requests[0]).is_empty());
    let messages = requests[0]["messages"].to_string();
    assert!(messages.contains("/media/chart.png"));
    assert!(messages.contains(quip_agent::bridge::BLOCKED_IMAGE_TEXT));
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

// Simulate a series of distinct answered turns with the same queue. Each
// turn must see its own images before the next turn can be delivered.
fn separate_turns(fixture: &mut Fixture) {
    fixture.executor.queue_modes = Some(Arc::new(|| QueueModes {
        follow_up: QueueMode::OneAtATime,
        ..QueueModes::default()
    }));
}

#[tokio::test]
async fn a_default_flush_sends_two_image_messages_and_text_in_one_request() {
    let server = ScriptedServer::start(None).await;
    let fixture = Fixture::new(server.endpoint.clone());
    queue_image(&fixture, "first.png", screenshot(&fixture, 0));
    queue_image(&fixture, "second.png", screenshot(&fixture, 1));
    queue_turn(&fixture, "Describe both.", vec![]);
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    let messages = requests[1]["messages"].as_array().unwrap();
    let batch = &messages[messages.len() - 3..];
    assert!(batch.iter().all(|m| m["role"] == "user"));
    for (message, label) in batch.iter().zip(["first.png", "second.png"]) {
        assert!(message_text(message).contains(label));
        assert_eq!(message_images(message).len(), 1);
    }
    assert_eq!(message_text(&batch[2]), "Describe both.");
}

#[tokio::test]
async fn repeated_image_turns_on_a_32k_context_keep_every_newest_image() {
    const TURNS: usize = 12;
    // Four full-resolution screenshots alone exceed even the 8K maximum
    // at this window. Try that case too, then repeat with smaller images.
    for (per_turn, resize) in [(1, false), (2, false), (4, false), (4, true)] {
        let server = ScriptedServer::start(None).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        separate_turns(&mut fixture);
        fixture.executor.policy = CompactionPolicy::for_capacity(32_768, 4_096)
            .unwrap()
            .with_overrides(compaction::ContextOverrides {
                reconstruction: Some(8_192),
                ..Default::default()
            });
        // The fixture's prompt and native tools are estimated at about 1,400
        // tokens. Grow them to about 10,000, near the 11,000 a daemon's full
        // tool set with the browser is estimated at.
        fixture.executor.custom_system_prompt = "Keep answers short. ".repeat(1_075).into();
        for turn in 0..TURNS {
            let attachments = (0..per_turn)
                .map(|index| {
                    let seed = turn * per_turn + index;
                    let image = if resize {
                        store(&fixture, &png_file(1280, 720, 1024, seed), "image/png")
                    } else {
                        screenshot(&fixture, seed)
                    };
                    (format!("shot-{seed}.png"), image)
                })
                .collect();
            queue_turn(&fixture, &format!("Turn {turn}: compare"), attachments);
        }
        let outcome = run(&fixture).await;
        if per_turn == 4 && !resize {
            assert!(
                matches!(&outcome, TurnOutcome::Blocked { reason } if reason.contains("reconstruction limit of 8192")),
                "{outcome:?}"
            );
            assert_eq!(compactions(&fixture), 0);
            assert!(!server.finish().iter().any(is_summary));
            let history = fixture.history();
            let NodePayload::Message(prompt) = &history.last().unwrap().payload else {
                panic!("expected an unsummarized image request");
            };
            assert_eq!(
                prompt
                    .content
                    .iter()
                    .filter(|b| matches!(b, ContentBlock::Image { .. }))
                    .count(),
                per_turn
            );
            continue;
        }
        assert!(
            matches!(outcome, TurnOutcome::Completed),
            "{per_turn} images per turn: {outcome:?}"
        );
        let requests = server.finish();
        let generations = requests
            .iter()
            .filter(|request| !is_summary(request))
            .collect::<Vec<_>>();
        // The fixture's own prompt, then one request per queued turn.
        assert_eq!(generations.len(), TURNS + 1, "{per_turn} images per turn");
        for (turn, request) in generations[1..].iter().enumerate() {
            let newest = request["messages"].as_array().unwrap().last().unwrap();
            assert_eq!(newest["role"], "user");
            assert!(
                message_text(newest).starts_with(&format!("Turn {turn}:")),
                "{per_turn} images per turn: turn {turn} was summarized away"
            );
            assert_eq!(
                message_images(newest).len(),
                per_turn,
                "turn {turn} must send its own images"
            );
        }
        assert!(
            requests.iter().any(is_summary),
            "{per_turn} images per turn never compacted"
        );
        assert!(compactions(&fixture) > 0);
    }
}

#[tokio::test]
async fn an_image_prompt_too_large_to_keep_beside_a_summary_blocks_unsummarized() {
    let server = ScriptedServer::start(None).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    fixture.executor.policy = CompactionPolicy::for_capacity(32_768, 4_096).unwrap();
    // Twelve screenshots need about 26,000 tokens, more than the 24,576-token
    // threshold before any history or tools.
    let attachments = (0..12)
        .map(|seed| (format!("shot-{seed}.png"), screenshot(&fixture, seed)))
        .collect();
    queue_turn(&fixture, "Compare", attachments);
    let outcome = run(&fixture).await;
    let TurnOutcome::Blocked { reason } = outcome else {
        panic!("expected a block, got {outcome:?}");
    };
    assert!(
        reason.starts_with("the newest message and its images need about"),
        "{reason}"
    );
    assert!(reason.ends_with("send fewer images"), "{reason}");
    let requests = server.finish();
    assert_eq!(
        requests.len(),
        1,
        "only the fixture's own prompt was answered"
    );
    assert!(!requests.iter().any(is_summary));
    assert_eq!(compactions(&fixture), 0);
    let history = fixture.history();
    let NodePayload::Message(prompt) = &history.last().unwrap().payload else {
        panic!("the queued prompt must stay in history");
    };
    assert_eq!(
        prompt
            .content
            .iter()
            .filter(|block| matches!(block, ContentBlock::Image { .. }))
            .count(),
        12
    );
}

#[tokio::test]
async fn the_request_image_limit_summarizes_older_turns_and_keeps_the_newest_image() {
    let server = ScriptedServer::start(None).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    separate_turns(&mut fixture);
    let limit = fixture.executor.request_options.max_images;
    for turn in 0..=limit {
        queue_turn(
            &fixture,
            &format!("Turn {turn}: compare"),
            vec![(format!("shot-{turn}.png"), screenshot(&fixture, turn))],
        );
    }
    let outcome = run(&fixture).await;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    let requests = server.finish();
    let summary = requests.iter().position(is_summary).expect("no compaction");
    assert_eq!(
        requests
            .iter()
            .filter(|request| is_summary(request))
            .count(),
        1
    );
    // Turns 0 through limit - 1 fit; the next one exceeded the image count.
    assert_eq!(summary, limit + 1);
    assert_eq!(sent_images(&requests[summary - 1]).len(), limit);
    let retried = &requests[summary + 1];
    assert_eq!(sent_images(retried).len(), 1);
    let newest = retried["messages"].as_array().unwrap().last().unwrap();
    assert!(message_text(newest).starts_with(&format!("Turn {limit}:")));
    assert_eq!(message_images(newest).len(), 1);
    assert_eq!(requests.len(), summary + 2);
}

#[tokio::test]
async fn backend_token_counts_cover_text_when_an_image_is_in_context() {
    let server = ScriptedServer::start(Some(5)).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let policy = CompactionPolicy::for_capacity(32_768, 4_096).unwrap();
    fixture.executor.policy = policy;
    // About 34,000 estimated tokens of text, which the backend counts as five.
    fixture.append(NodePayload::Message(Message::text(
        Role::Assistant,
        "x".repeat(30_000),
    )));
    let source = screenshot(&fixture, 0);
    fixture.append(user_image("What changed on screen?", source));
    let projection = project_native(&fixture.history()).unwrap();
    let estimate = compaction::estimate_messages_for_context(&projection.messages, true).tokens;
    assert!(estimate > policy.trigger_tokens());

    let outcome = run(&fixture).await;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    assert_eq!(
        compactions(&fixture),
        0,
        "the byte estimate must not compact"
    );
    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    assert!(is_count(&requests[0]));
    assert!(sent_images(&requests[0]).is_empty());
    assert!(!requests[0].to_string().contains("base64"));
    assert_eq!(sent_images(&requests[1]).len(), 1);
    assert_eq!(
        requests[0]["messages"].as_array().unwrap().len(),
        requests[1]["messages"].as_array().unwrap().len()
    );
}

#[tokio::test]
async fn capacity_recovery_retries_with_the_newest_image_prompt_unsummarized() {
    let server = FakeServer::start(vec![
        capacity_error(),
        answer("Earlier the user asked for a file report."),
        answer("The screenshot shows the report."),
    ])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    fixture.append(NodePayload::Message(Message::text(
        Role::Assistant,
        "The report is ready.",
    )));
    let source = screenshot(&fixture, 0);
    fixture.append(user_image("Does this match the report?", source));
    let outcome = run(&fixture).await;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    assert_eq!(compactions(&fixture), 1);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert!(is_summary(&requests[1]));
    let retried = &requests[2];
    assert_eq!(sent_images(retried).len(), 1);
    let newest = retried["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(message_text(newest), "Does this match the report?");
    let history: Vec<_> = retried["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(message_text)
        .filter(|text| text.contains("Write a file, read it"))
        .collect();
    assert_eq!(history.len(), 1, "the earlier request only appears once");
    assert!(history[0].contains("Earlier the user asked for a file report."));
    assert!(history[0].contains("Selected earlier user messages"));
    assert!(!retried.to_string().contains("The report is ready."));
}

#[tokio::test]
async fn capacity_recovery_preserves_a_queued_image_and_the_prompt_after_it() {
    let server = FakeServer::start(vec![
        capacity_error(),
        answer("The user received the file report."),
        answer("Both prompts have been answered."),
    ])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    fixture.append(NodePayload::Message(Message::text(
        Role::Assistant,
        "The report is ready.",
    )));
    fixture.append(user_image(
        "Compare the screenshot.",
        screenshot(&fixture, 0),
    ));
    fixture.append(NodePayload::Message(Message::text(
        Role::User,
        "Check the total as well.",
    )));
    let outcome = run(&fixture).await;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert!(is_summary(&requests[1]));
    assert!(!requests[1].to_string().contains("Compare the screenshot."));
    let retried = &requests[2];
    let messages = retried["messages"].as_array().unwrap();
    let last = messages.len() - 1;
    assert_eq!(sent_images(retried).len(), 1);
    assert_eq!(message_text(&messages[last - 1]), "Compare the screenshot.");
    assert_eq!(message_text(&messages[last]), "Check the total as well.");
}
