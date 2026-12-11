//! Sizing the fill-and-recall prompt with the backend's token count.

use crate::fake_omlx::{ALIAS, FakeOmlx, IMAGE_TOKENS, KEY, Script};
use quip_models::{
    CompletionRequest, RequestMessage, UserContent,
    vision::{ImageTokenProfile, read_image_dimensions},
};
use quip_runtime::{
    capacity::probe::{
        Calibration, MAX_SIZING_COUNTS, Markers, Oracle, OracleError, ProbeImage, RecallPrompt,
        RecallSpec, SIZING_WINDOW_TOKENS,
    },
    engine::omlx::OmlxOracle,
};
use quip_types::ToolDefinition;
use serde_json::json;
use std::sync::Arc;

pub fn spec(image: bool) -> RecallSpec {
    RecallSpec {
        system: "You are Quip, a coding agent. ".repeat(200),
        tools: vec![ToolDefinition {
            name: "read".into(),
            description: "Read a file from the workspace.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
            }),
        }],
        seed: 0x5eed_c0de,
        image: image.then(|| ProbeImage::largest(ImageTokenProfile::Qwen4Omlx)),
    }
}

pub fn oracle(server: &FakeOmlx) -> OmlxOracle {
    OmlxOracle::connect(server.address, KEY, ALIAS, std::process::id()).unwrap()
}

/// A tokenizer whose filler costs more tokens per character as the prompt
/// grows, so the calibration's rate is wrong for every large prompt.
fn growing(chars: usize) -> u64 {
    let base = chars.div_ceil(4) as f64;
    (base + base * base / 4_000_000.0) as u64
}

#[tokio::test]
async fn sizing_lands_below_the_target_within_three_counts() {
    let server = FakeOmlx::start(Script {
        tokens: Arc::new(growing),
        ..Script::default()
    })
    .await;
    let oracle = oracle(&server);
    let spec = spec(true);
    let calibration = Calibration::measure(oracle.provider(), &spec)
        .await
        .unwrap();
    assert_eq!(server.with(|script| script.token_counts), 2);
    // The fixed cost includes the image at oMLX's largest size.
    assert!(calibration.overhead_tokens() > IMAGE_TOKENS);
    assert!(calibration.chars_per_token() > 3.5 && calibration.chars_per_token() < 4.0);

    let mut counts = 2;
    for target in [40_000, 131_072, 262_144, 400_000] {
        let prompt = RecallPrompt::build(
            oracle.provider(),
            &spec,
            &calibration,
            Markers::random().unwrap(),
            target,
        )
        .await
        .unwrap();
        let counted = prompt.counted_tokens();
        assert!(
            counted <= target && counted >= target - SIZING_WINDOW_TOKENS,
            "{target}: {counted}"
        );
        assert!(
            (1..=MAX_SIZING_COUNTS).contains(&prompt.counts()),
            "{prompt:?}"
        );
        counts += prompt.counts() as usize;
        // Each count is one call to the backend's tokenizer.
        assert_eq!(server.with(|script| script.token_counts), counts);
    }

    // A target the fixed cost alone exceeds cannot be sized.
    let error = RecallPrompt::build(
        oracle.provider(),
        &spec,
        &calibration,
        Markers::random().unwrap(),
        calibration.overhead_tokens(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, OracleError::Sizing { counts: 0, .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn markers_sit_at_the_filler_s_ends_and_thirds_before_the_image() {
    let server = FakeOmlx::start(Script::default()).await;
    let oracle = oracle(&server);
    let spec = spec(true);
    let calibration = Calibration::measure(oracle.provider(), &spec)
        .await
        .unwrap();
    let markers = Markers::random().unwrap();
    let prompt = RecallPrompt::build(
        oracle.provider(),
        &spec,
        &calibration,
        markers.clone(),
        65_536,
    )
    .await
    .unwrap();
    // A count that follows the filler linearly is sized in one.
    assert_eq!(prompt.counts(), 1, "{prompt:?}");
    let positions = prompt.marker_positions();
    for (position, expected) in positions.iter().zip([0.0, 1.0 / 3.0, 2.0 / 3.0, 1.0]) {
        assert!((position - expected).abs() < 0.001, "{positions:?}");
    }

    let request: CompletionRequest = prompt.request();
    assert!(
        !request.ignore_eos,
        "oMLX cannot generate past the end token"
    );
    let [
        RequestMessage::System { content: system },
        RequestMessage::User { content },
    ] = request.messages.as_slice()
    else {
        panic!("a system prompt and one user message")
    };
    assert_eq!(system, &spec.system);
    assert_eq!(request.tools, spec.tools);
    let [
        UserContent::Text(filled),
        UserContent::Image(image),
        UserContent::Text(instruction),
    ] = content.as_slice()
    else {
        panic!("the filler, the image and the instruction in that order")
    };
    // The markers appear in order, at the filler's start and end and between.
    let at: Vec<usize> = markers
        .codes()
        .iter()
        .map(|code| filled.find(code.as_str()).unwrap())
        .collect();
    assert!(at.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(at[0] < 16 && filled.len() - at[3] < 16);
    for (index, &offset) in at.iter().enumerate().skip(1).take(2) {
        let share = offset as f64 / filled.len() as f64;
        assert!((share - index as f64 / 3.0).abs() < 0.01, "{share}");
    }
    assert!(instruction.contains("codes of markers A, B, C and D"));
    // The request offers the tools, so the instruction rules out calling one.
    assert!(instruction.ends_with("Answer in text; do not call a tool."));

    // The image is oMLX's largest, and the token count charges it as such.
    let quip_models::ImageSource::Inline { media_type, bytes } = image else {
        panic!("an inline image")
    };
    assert_eq!(media_type, "image/png");
    let dimensions = read_image_dimensions(std::io::Cursor::new(bytes)).unwrap();
    assert_eq!((dimensions.width, dimensions.height), (2_048, 2_048));
    let text_only = Calibration::measure(oracle.provider(), &spec_without_image())
        .await
        .unwrap();
    assert_eq!(
        calibration.overhead_tokens() - text_only.overhead_tokens(),
        IMAGE_TOKENS
    );
}

fn spec_without_image() -> RecallSpec {
    spec(false)
}

#[tokio::test]
async fn a_text_only_prompt_has_no_image() {
    let server = FakeOmlx::start(Script::default()).await;
    let oracle = oracle(&server);
    let spec = spec(false);
    let calibration = Calibration::measure(oracle.provider(), &spec)
        .await
        .unwrap();
    let prompt = RecallPrompt::build(
        oracle.provider(),
        &spec,
        &calibration,
        Markers::random().unwrap(),
        20_000,
    )
    .await
    .unwrap();
    assert!(!prompt.has_image());
    let request = prompt.request();
    let RequestMessage::User { content } = request.messages.last().unwrap() else {
        panic!("a user message")
    };
    assert!(
        content
            .iter()
            .all(|part| matches!(part, UserContent::Text(_)))
    );
}
