use super::*;
use crate::capacity::plan::GRANULARITY;

const PASS: MacValidation = MacValidation::Passed { peak_bytes: None };

fn refined(inputs: MacSearchInputs) -> MacSearch {
    let mut search = MacSearch::new(inputs);
    search.refine();
    search
}

fn finish(search: &mut MacSearch, ceiling: u64) -> MacResult {
    while let Some(context) = search.candidate() {
        assert!(search.validations() < MAX_MAC_REFINED_VALIDATIONS);
        let outcome = if context <= ceiling {
            PASS
        } else {
            MacValidation::ContractAbort
        };
        search.record(outcome, |_| false);
    }
    search.result()
}

#[test]
fn refinement_finds_every_aligned_ceiling_from_calibration_to_model_limit() {
    let calibrated = mac_inputs().calibrated;
    for ceiling in (calibrated..=LIMIT).step_by(GRANULARITY as usize) {
        let mut search = refined(mac_inputs());
        let mut low = calibrated;
        let mut high = LIMIT + GRANULARITY;
        while let Some(context) = search.candidate() {
            assert!(search.validations() < MAX_MAC_REFINED_VALIDATIONS);
            assert!(context.is_multiple_of(GRANULARITY));
            assert!(low < context && context < high);
            let outcome = if context <= ceiling {
                low = context;
                PASS
            } else {
                high = context;
                MacValidation::RecallFailed
            };
            search.record(outcome, |_| panic!("ordinary step up"));
            assert_eq!(
                search.validated().map(|result| result.context_tokens),
                (low > calibrated).then_some(low)
            );
        }
        assert_eq!((low, high), (ceiling, ceiling + GRANULARITY));
        let result = search.result();
        assert_eq!(result.context_tokens, ceiling);
        assert_eq!(result.validated, ceiling > calibrated);
        assert!(!result.limited_by.contains("untested"));
        if ceiling == LIMIT {
            assert!(result.limited_by.contains("model limit"));
        }
    }
}

#[test]
fn refinement_uses_the_observed_overrun_then_closes_the_gap_above_the_pass() {
    let mut search = refined(MacSearchInputs {
        budget_bytes: 96 * GIB,
        resident_bytes: 63_760_562_752,
        bytes_per_token: 35_872,
        ..mac_inputs()
    });
    assert_eq!(search.candidate(), Some(LIMIT));
    search.record_with_footprint(
        MacValidation::ContractAbort,
        Some((63_760_562_752, 111_651_584_792)),
        always,
    );
    assert_eq!(search.candidate(), Some(749_568));
    assert_eq!(search.validated(), None);
    search.record(PASS, always);
    let partial = search.validated().unwrap();
    assert_eq!(partial.context_tokens, 749_568);
    assert_eq!(partial.limited_by, "753,664 to 1,044,480 tokens untested");
    let result = finish(&mut search, 792_000);
    assert_eq!(result.context_tokens, 790_528);
    assert_eq!(
        result.limited_by,
        "the resource contract stopped 794,624 tokens"
    );
    assert!(search.validations() > MAX_MAC_VALIDATIONS);
}

#[test]
fn refinement_retries_a_guard_refusal_before_bisecting() {
    let mut search = refined(mac_inputs());
    let prompt_tokens = search.candidate().unwrap() - VALIDATION_MARGIN_TOKENS;
    search.record(
        MacValidation::GuardRejected {
            rejection: guard_rejection(prompt_tokens),
            prompt_tokens,
        },
        always,
    );
    assert_eq!(search.candidate(), Some(454_656));
    let result = finish(&mut search, 471_040);
    assert_eq!(result.context_tokens, 471_040);
    assert_eq!(
        result.limited_by,
        "the resource contract stopped 475,136 tokens"
    );
}

#[test]
fn refinement_uses_the_timed_miss_as_its_upper_bound() {
    let mut search = MacSearch::new(mac_inputs());
    search.schedule(410_000, 262_144);
    let tried = search.candidate();
    assert_eq!(tried, Some(409_600));
    search.refine_current();
    search.record(MacValidation::ContractAbort, always);
    assert_eq!(search.candidate(), Some(step_down(409_600)));
    let result = finish(&mut search, LIMIT);
    assert_eq!(result.context_tokens, 405_504);
    assert_eq!(
        result.limited_by,
        "the resource contract stopped 409,600 tokens"
    );
}

#[test]
fn refinement_reports_a_single_untested_size_until_it_is_measured() {
    let mut search = refined(mac_inputs());
    search.seed(Some(790_528), Some(798_720));
    assert_eq!(search.candidate(), Some(790_528));
    search.record(PASS, always);
    assert_eq!(search.candidate(), Some(794_624));
    assert_eq!(search.result().limited_by, "794,624 tokens untested");
    search.record(MacValidation::DecodeSlow, always);
    assert_eq!(search.candidate(), None);
    assert_eq!(search.result().context_tokens, 790_528);
    assert_eq!(
        search.result().limited_by,
        "decode was too slow at 794,624 tokens"
    );
}

#[test]
fn refinement_starts_near_a_previous_miss_and_rechecks_any_previous_pass() {
    let mut search = refined(MacSearchInputs {
        bytes_per_token: 32 * KIB,
        ..mac_inputs()
    });
    search.seed(None, Some(802_816));
    assert_eq!(search.candidate(), Some(778_240));
    assert_eq!(search.validated(), None);
    let result = finish(&mut search, LIMIT);
    assert_eq!(result.context_tokens, 798_720);
    assert_eq!(
        result.limited_by,
        "an earlier validation failed at 802,816 tokens"
    );

    let mut search = refined(mac_inputs());
    search.seed(Some(778_240), Some(802_816));
    assert_eq!(search.candidate(), Some(778_240));
    assert_eq!(search.validated(), None);
    assert!(!search.result().validated);
    search.record(MacValidation::DecodeSlow, always);
    assert_eq!(search.validated(), None);
    let result = finish(&mut search, 172_032);
    assert!(result.validated);
    assert_eq!(result.context_tokens, 172_032);
}

#[test]
fn refinement_never_counts_a_calibration_or_malformed_seed_as_a_pass() {
    let mut search = refined(mac_inputs());
    let calibrated = mac_inputs().calibrated;
    search.seed(Some(calibrated), Some(calibrated + GRANULARITY));
    assert_eq!(search.candidate(), None);
    assert_eq!(search.validated(), None);
    assert!(!search.result().validated);

    for invalid in [calibrated, 701_234, LIMIT + GRANULARITY] {
        let mut search = refined(mac_inputs());
        search.seed(Some(invalid), Some(invalid));
        assert_eq!(search.candidate(), Some(search.predicted()));
        assert_eq!(search.validated(), None);
        let result = finish(&mut search, calibrated);
        assert!(!result.validated);
        assert_eq!(result.context_tokens, calibrated);
    }
}

#[test]
fn refinement_respects_the_budget_shared_by_all_copies() {
    let mut search = refined(MacSearchInputs {
        instances: 2,
        ..mac_inputs()
    });
    search.seed(Some(778_240), None);
    assert_eq!(search.candidate(), Some(327_680));
    search.record(PASS, always);
    assert_eq!(search.candidate(), None);
    assert!(search.result().limited_by.contains("all copies busy"));
    // A miss on a speculative step up must not widen the concurrent
    // plan beyond the prediction, even between two observed bounds.
    let mut step = MacSearch::new(MacSearchInputs {
        instances: 2,
        ..mac_inputs()
    });
    step.record(
        MacValidation::Passed {
            peak_bytes: Some(1),
        },
        always,
    );
    assert!(step.stepping_up());
    step.refine_current();
    step.record(MacValidation::ContractAbort, always);
    assert_eq!(step.candidate(), None);
    assert_eq!(step.result().context_tokens, step.predicted());

    let tight = refined(MacSearchInputs {
        resident_bytes: mac_inputs().budget_bytes,
        ..mac_inputs()
    });
    assert_eq!(tight.candidate(), None);
    assert_eq!(tight.validated(), None);
}

#[test]
fn refinement_preserves_the_best_pass_and_untried_range_at_the_attempt_limit() {
    let mut search = refined(MacSearchInputs {
        model_limit: 1 << 30,
        ..mac_inputs()
    });
    let result = finish(&mut search, u64::MAX);
    assert_eq!(search.validations(), MAX_MAC_REFINED_VALIDATIONS);
    assert!(result.validated);
    assert!(result.context_tokens > search.predicted());
    assert!(result.context_tokens < 1 << 30);
    assert!(
        result
            .limited_by
            .ends_with("to 1,073,741,824 tokens untested")
    );
}
