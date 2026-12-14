use super::*;

/// One second per 1,024 tokens, ten seconds per reply and five per reload.
fn times(trial: Trial, prompt: u64, stage: Stage, limit: Option<u64>) -> (u64, u64) {
    let estimate = trial.estimate(prompt, stage, 1_024, 5, limit, Duration::from_secs(2_400));
    let eta = estimate.at(Duration::ZERO, None).unwrap();
    (eta.seconds, eta.with_retries_seconds)
}

#[test]
fn retries_drop_completed_loads_and_attempts() {
    let first = 184_320 - VALIDATION_MARGIN_TOKENS;
    let lower = first - GRANULARITY;
    let load = Stage::Load(Duration::from_secs(90));
    let ceiling = |stage| times(Trial::Ceiling, first, stage, None);
    // Two recall attempts at each context, with only one warm reload.
    let both = 2 * 189 + 5 + 2 * 185;
    assert_eq!(ceiling(load), (90 + 189, 90 + both));
    assert_eq!(ceiling(Stage::ShortRetry(11_264)), (21 + 189, 21 + both));
    assert_eq!(ceiling(Stage::Validate), (189, both));
    assert_eq!(ceiling(Stage::RecallRetry), (189, both - 189));
    assert_eq!(
        times(Trial::Lower, lower, Stage::Validate, None),
        (185, 370)
    );
    assert_eq!(
        times(Trial::Lower, lower, Stage::RecallRetry, None),
        (185, 185)
    );
    let minimum = MINIMUM_CONTEXT - VALIDATION_MARGIN_TOKENS;
    assert_eq!(
        times(Trial::Ceiling, minimum, Stage::Validate, None),
        (41, 82)
    );
}

#[test]
fn partial_offload_follows_only_the_winning_ceiling() {
    // Stepping down from 196 Ki to 192 Ki changes the fitted target
    // from 320 Ki to 256 Ki. The retry path loads only the latter.
    let prompt = 196 * 1_024 - VALIDATION_MARGIN_TOKENS;
    let estimate = times(Trial::Ceiling, prompt, Stage::Validate, Some(1_048_576));
    assert_eq!(estimate, (205 + 5 + 329, 2 * (205 + 201 + 265) + 10));
    let fitted = 256 * 1_024 - VALIDATION_MARGIN_TOKENS;
    assert_eq!(
        times(Trial::Fitted, fitted, Stage::Validate, Some(1_048_576)),
        (265, 530)
    );
}

#[test]
fn full_context_only_retries_recall() {
    let prompt = quip_types::FULL_CONTEXT_MAX_INPUT;
    let once = prompt.div_ceil(1_024) + REPLY_SECONDS;
    assert_eq!(
        times(Trial::Fitted, prompt, Stage::Validate, None),
        (once, 2 * once)
    );
    assert_eq!(
        times(Trial::Fitted, prompt, Stage::RecallRetry, None),
        (once, once)
    );
}

#[test]
fn a_slow_load_cannot_spend_the_validation_estimate() {
    let eta = Trial::Fitted.estimate(
        27 * 1_024,
        Stage::Load(Duration::from_secs(5)),
        1_024,
        5,
        None,
        Duration::from_secs(300),
    );
    assert_eq!(eta.at(Duration::from_secs(4), None).unwrap().seconds, 38);
    for elapsed in [5, 30] {
        assert!(eta.at(Duration::from_secs(elapsed), None).is_none());
    }
}
