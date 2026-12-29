use super::*;
use quip_models::vision::{ImageTokenProfile, read_image_dimensions};
use std::io::Read;

fn markers() -> Markers {
    Markers::from_codes(["1A2B-3C4D", "5E6F-7081", "92A3-B4C5", "D6E7-F809"].map(String::from))
        .unwrap()
}

#[test]
fn recall_accepts_any_layout_of_the_codes_and_rejects_reordering() {
    let markers = markers();
    for response in [
        "1A2B-3C4D 5E6F-7081 92A3-B4C5 D6E7-F809\n1\n2\n3",
        "  1A2B-3C4D   5E6F-7081\t92A3-B4C5  D6E7-F809  \n1\n",
        "\n\n1A2B-3C4D 5E6F-7081 92A3-B4C5 D6E7-F809\r\n1\r\n",
        "1A2B-3C4D 5E6F-7081 92A3-B4C5 D6E7-F809",
        "1A2B-3C4D, 5E6F-7081, 92A3-B4C5, D6E7-F809\n1",
        "Markers: 1A2B-3C4D 5E6F-7081 92A3-B4C5 D6E7-F809",
        "1A2B-3C4D\n5E6F-7081\n92A3-B4C5\nD6E7-F809",
        "1A2B-3C4D 5E6F-7081 92A3-B4C5 D6E7-F809 D6E7-F809\n1",
        // Layouts the model chose on the RTX 4090.
        "Marker A: 1A2B-3C4D.\nMarker B: 5E6F-7081.\nMarker C: 92A3-B4C5.\nMarker D: D6E7-F809.\n1",
        "<tool_call>\n{\"name\": \"read\", \"arguments\": {\"path\": \"1A2B-3C4D 5E6F-7081 \
         92A3-B4C5 D6E7-F809\"}}\n</tool_call>",
    ] {
        assert!(markers.recalled(response), "{response:?}");
    }
    for response in [
        "5E6F-7081 1A2B-3C4D 92A3-B4C5 D6E7-F809\n1",
        "1A2B-3C4D 5E6F-7081 92A3-B4C5\n1",
        "1A2B-3C4D 5E6F-7081 92A3-B4C5 0000-0000 D6E7-F809",
        "1a2b-3c4d 5e6f-7081 92a3-b4c5 d6e7-f809\n1",
        "X1A2B-3C4D 5E6F-7081 92A3-B4C5 D6E7-F809",
        // The labels instead of the codes, which the RTX 4090's model wrote
        // for an instruction to "list markers A, B, C and D".
        "A B C D\n1\n2",
        "",
    ] {
        assert!(!markers.recalled(response), "{response:?}");
    }
}

#[test]
fn markers_are_four_distinct_hexadecimal_codes() {
    for _ in 0..32 {
        let markers = Markers::random().unwrap();
        assert!(Markers::from_codes(markers.codes().clone()).is_some());
    }
    assert_ne!(Markers::random().unwrap(), Markers::random().unwrap());
    for codes in [
        ["1A2B-3C4D", "1A2B-3C4D", "92A3-B4C5", "D6E7-F809"],
        ["1a2b-3c4d", "5E6F-7081", "92A3-B4C5", "D6E7-F809"],
        ["1A2B3C4D", "5E6F-7081", "92A3-B4C5", "D6E7-F809"],
        ["1A2B-3C4G", "5E6F-7081", "92A3-B4C5", "D6E7-F809"],
        ["1A2B-3C4D-", "5E6F-7081", "92A3-B4C5", "D6E7-F809"],
    ] {
        assert!(
            Markers::from_codes(codes.map(String::from)).is_none(),
            "{codes:?}"
        );
    }
    // Debug output never shows the codes.
    assert_eq!(format!("{:?}", markers()), "Markers(..)");
}

#[test]
fn the_filler_is_deterministic_whole_words_within_its_length() {
    let first = recall::filler_for_tests(53_819, 10_000);
    assert_eq!(first, recall::filler_for_tests(53_819, 10_000));
    assert_ne!(first, recall::filler_for_tests(53_820, 10_000));
    assert!(first.len() <= 10_000 && first.len() > 10_000 - 8);
    assert!(
        first
            .split(' ')
            .all(|word| !word.is_empty() && word.bytes().all(|byte| byte.is_ascii_lowercase()))
    );
    // A longer filler starts with the shorter one, so sizing moves only its
    // end.
    assert!(recall::filler_for_tests(53_819, 20_000).starts_with(&first));
    assert_eq!(recall::filler_for_tests(1, 0), "");
}

/// Decode `png`'s chunks, checking each CRC, and return the header and the
/// inflated image data.
fn decode_png(png: &[u8]) -> (Vec<u8>, Vec<u8>) {
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    let (mut header, mut data, mut rest) = (Vec::new(), Vec::new(), &png[8..]);
    while !rest.is_empty() {
        let length = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        let (kind, body) = (&rest[4..8], &rest[8..8 + length]);
        let crc = u32::from_be_bytes(rest[8 + length..12 + length].try_into().unwrap());
        let mut expected = flate2::Crc::new();
        expected.update(kind);
        expected.update(body);
        assert_eq!(crc, expected.sum());
        match kind {
            b"IHDR" => header = body.to_vec(),
            b"IDAT" => data.extend_from_slice(body),
            b"IEND" => assert!(body.is_empty()),
            _ => panic!("unexpected chunk"),
        }
        rest = &rest[12 + length..];
    }
    let mut pixels = Vec::new();
    flate2::read::ZlibDecoder::new(data.as_slice())
        .read_to_end(&mut pixels)
        .unwrap();
    (header, pixels)
}

#[test]
fn the_image_is_the_largest_each_backend_takes() {
    for (profile, side, tokens) in [
        (ImageTokenProfile::Qwen4Omlx, 2_048, 4_098),
        (ImageTokenProfile::Qwen4LlamaCpp, 1_472, 2_118),
        (ImageTokenProfile::MuseGlimmer, 1_792, 4_098),
        (ImageTokenProfile::MistralNano, 1_540, 3_080),
    ] {
        let image = ProbeImage::largest(profile);
        assert_eq!(image.dimensions().width, side);
        assert_eq!(image.dimensions().height, side);
        assert_eq!(image.tokens(), tokens);
        assert_eq!(image.tokens(), profile.unknown_image_tokens());
        // Quip's provider charges the image from its stored header.
        assert_eq!(
            read_image_dimensions(std::io::Cursor::new(image.png())),
            Some(image.dimensions())
        );
        let (header, pixels) = decode_png(image.png());
        assert_eq!(
            &header[..8],
            [side.to_be_bytes(), side.to_be_bytes()].concat()
        );
        assert_eq!(&header[8..], [8, 2, 0, 0, 0]);
        assert_eq!(pixels.len(), side as usize * (1 + 3 * side as usize));
        // It fits the provider's per-image limit.
        assert!(image.png().len() < quip_models::StreamLimits::default().image_bytes);
        assert_eq!(image, ProbeImage::largest(profile));
    }
}

#[test]
fn answers_pass_only_when_complete_recalled_and_counted_exactly() {
    let answer = Answer {
        recalled: true,
        complete: true,
        prompt_tokens: Some(131_000),
        counted_tokens: 131_000,
        output_tokens: Some(256),
        first_token: Some(std::time::Duration::from_secs(60)),
        elapsed: std::time::Duration::from_millis(65_100),
    };
    assert!(answer.passed());
    let rate = answer.decode_tokens_per_second().unwrap();
    assert!((rate - 50.0).abs() < 1e-9, "{rate}");
    for failed in [
        Answer {
            recalled: false,
            ..answer.clone()
        },
        Answer {
            complete: false,
            ..answer.clone()
        },
        Answer {
            prompt_tokens: Some(131_001),
            ..answer.clone()
        },
        Answer {
            prompt_tokens: None,
            ..answer.clone()
        },
    ] {
        assert!(!failed.passed());
    }
    let unmeasured = Answer {
        output_tokens: Some(1),
        ..answer.clone()
    };
    assert_eq!(unmeasured.decode_tokens_per_second(), None);
    let no_token = Answer {
        first_token: None,
        ..answer
    };
    assert_eq!(no_token.decode_tokens_per_second(), None);
}

/// A backend's own text can echo the request, so only the kind and status
/// of a model error stay.
#[test]
fn model_errors_become_oracle_errors_without_payloads() {
    use quip_models::{ErrorKind, ModelError};
    let echo = "Traceback (most recent call last):\n  input: {'system': 'Project notes: \
                deploy with the staging key'}";
    let error = |kind, status| {
        OracleError::from(ModelError {
            status,
            ..ModelError::new(kind, echo)
        })
    };
    assert_eq!(
        error(ErrorKind::MemoryAdmission, Some(507)),
        OracleError::OutOfMemory("HTTP 507".into())
    );
    assert_eq!(
        error(ErrorKind::MemoryAdmission, None).to_string(),
        "the backend ran out of memory: during the response"
    );
    for kind in [ErrorKind::Transport, ErrorKind::UncertainResponse] {
        assert_eq!(error(kind, None), OracleError::Disconnected);
    }
    assert_eq!(error(ErrorKind::Cancelled, None), OracleError::Cancelled);
    assert_eq!(
        error(ErrorKind::Protocol, None),
        OracleError::Backend("the backend reported a protocol error".into())
    );
    assert_eq!(
        error(ErrorKind::Backend, Some(500)).to_string(),
        "the backend reported an error (HTTP 500)"
    );
    for kind in [
        ErrorKind::Unsupported,
        ErrorKind::ContextOverflow,
        ErrorKind::InvalidRequest,
        ErrorKind::Authentication,
        ErrorKind::RateLimited,
        ErrorKind::Truncated,
        ErrorKind::LimitExceeded,
    ] {
        let text = error(kind, Some(422)).to_string();
        assert!(text.starts_with("the backend reported "), "{text}");
        assert!(text.ends_with(" (HTTP 422)"), "{text}");
        for secret in ["Traceback", "Project", "staging", "\n"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

/// A spec's debug output gives sizes, never the system prompt or the tool
/// schemas, which can hold the user's project context.
#[test]
fn a_spec_s_debug_output_keeps_its_text_out() {
    let spec = RecallSpec {
        system: "Project notes from AGENTS.md: deploy with the staging key".into(),
        tools: vec![quip_types::ToolDefinition {
            name: "private_lookup".into(),
            description: "Search the customer ledger.".into(),
            parameters: serde_json::json!({"type": "object"}),
        }],
        seed: 7,
        image: Some(ProbeImage::largest(ImageTokenProfile::Qwen4LlamaCpp)),
    };
    let debug = format!("{spec:?}");
    for secret in ["AGENTS", "staging", "private_lookup", "ledger"] {
        assert!(!debug.contains(secret), "{debug}");
    }
    assert!(debug.contains("system_bytes: 57"), "{debug}");
    assert!(debug.contains("tools: 1"), "{debug}");
    assert!(debug.contains("seed: 7"), "{debug}");
    assert!(debug.contains("ProbeImage"), "{debug}");
}

#[test]
fn prefill_estimates_count_only_new_work_and_expire_when_updates_stop() {
    use quip_models::PromptProgress;
    use std::time::Duration;
    let mut timer = quip_models::PromptTimer::default();
    let counts = PromptProgress {
        total: 100_000,
        cache: 80_000,
        processed: 85_000,
        time_ms: 10_000,
    };
    let mut progress = super::ProbeProgress {
        step: super::StepProgress {
            eta: Some(Duration::from_secs(120)),
            ..Default::default()
        },
        ..Default::default()
    };
    progress.observe_prompt(PromptUpdate::Reading(counts), &mut timer);
    let start = progress.prefill.unwrap().1;
    let after = |seconds| start + Duration::from_secs(seconds);
    assert_eq!(progress.remaining_seconds(start), Some(30));
    assert_eq!(progress.remaining_seconds(after(3)), Some(27));
    assert_eq!(progress.remaining_seconds(after(15)), None);
    assert_eq!(
        progress
            .prompt_status(after(18))
            .unwrap()
            .last_update_seconds,
        18
    );
    progress.observe_prompt(
        PromptUpdate::Reading(PromptProgress {
            processed: 100_000,
            ..counts
        }),
        &mut timer,
    );
    assert_eq!(progress.remaining_seconds(start), None);
    progress.observe_prompt(
        PromptUpdate::Reading(PromptProgress {
            processed: 80_000,
            ..counts
        }),
        &mut timer,
    );
    // A cache hit alone cannot measure prompt speed. The step estimate
    // includes an allowance for reply generation.
    assert_eq!(progress.remaining_seconds(after(2)), None);
    assert_eq!(progress.remaining_seconds(after(20)), None);
    assert_eq!(
        PromptProgress {
            processed: 99_999,
            ..counts
        }
        .remaining_seconds(),
        Some(1)
    );
    assert_eq!(
        PromptProgress {
            total: u64::MAX,
            time_ms: u64::MAX,
            ..counts
        }
        .remaining_seconds(),
        None
    );
}

#[test]
fn a_probe_estimates_slowdown_only_within_one_prompt() {
    let mut progress = ProbeProgress::default();
    let mut timer = quip_models::PromptTimer::default();
    let reading = |x: u64| {
        PromptUpdate::Reading(quip_models::PromptProgress {
            total: 800_000,
            processed: x * 100_000,
            cache: 0,
            time_ms: (30 * x + x * x) * 1000,
        })
    };
    for x in 1..=4 {
        progress.observe_prompt(reading(x), &mut timer);
    }
    let at = progress.prefill.unwrap().1;
    assert!(progress.remaining_seconds(at).unwrap().abs_diff(168) <= 1);
    assert!(
        progress
            .remaining_seconds(at + Duration::from_secs(4))
            .unwrap()
            .abs_diff(164)
            <= 1
    );
    assert_eq!(
        progress.remaining_seconds(at + Duration::from_secs(15)),
        None
    );
    progress.observe_prompt(PromptUpdate::Reply, &mut timer);
    assert_eq!(progress.remaining_seconds(at), None);
    progress.observe_prompt(reading(5), &mut timer);
    assert_eq!(
        progress.remaining_seconds(progress.prefill.unwrap().1),
        Some(105)
    );
}

#[test]
fn a_late_follower_sees_only_the_remaining_step_time() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let mut progress = super::ProbeProgress {
        step: super::StepProgress {
            eta: Some(Duration::from_secs(155)),
            ..Default::default()
        },
        step_started: Some(start),
        ..Default::default()
    };
    let after = |seconds| start + Duration::from_secs(seconds);
    assert_eq!(progress.remaining_seconds(start), Some(155));
    assert_eq!(progress.remaining_seconds(after(30)), Some(125));
    assert_eq!(progress.remaining_seconds(after(155)), None);
    assert_eq!(progress.remaining_seconds(after(500)), None);
    progress.step_started = Some(after(500));
    assert_eq!(progress.remaining_seconds(after(502)), Some(153));
    progress.step.eta = None;
    assert_eq!(progress.remaining_seconds(after(503)), None);
}

#[test]
fn a_reply_ends_the_prompt_estimate_even_without_a_final_counter() {
    for counters in [false, true] {
        let mut progress = ProbeProgress {
            step: StepProgress {
                eta: Some(Duration::from_secs(120)),
                detail: "Validating".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut timer = quip_models::PromptTimer::default();
        if counters {
            progress.observe_prompt(
                PromptUpdate::Reading(quip_models::PromptProgress {
                    total: 100_000,
                    cache: 0,
                    processed: 99_000,
                    time_ms: 99_000,
                }),
                &mut timer,
            );
            assert!(progress.prompt_status(Instant::now()).is_some());
        }
        progress.observe_prompt(PromptUpdate::Reply, &mut timer);
        assert!(progress.prompt_status(Instant::now()).is_none());
        assert!(progress.remaining_seconds(Instant::now()).is_none());
        assert_eq!(progress.step.detail, "Checking reply");
    }
}
