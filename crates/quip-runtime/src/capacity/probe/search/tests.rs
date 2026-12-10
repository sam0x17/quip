use super::*;
use crate::capacity::{
    CalibrationPoint, PredictedLoad, VramPoint,
    plan::{
        GIB, MIB, ProjectorPlacement, QWEN4_B13085_OVERHEAD, VramModel, available_vram,
        largest_context,
    },
    probe::{GuardRejection, LoadCosts, LoadPrediction},
};
use quip_models::catalog::{MODEL_CATALOG, linux_ladder};
use std::time::Duration;

const KIB: u64 = 1024;
const LIMIT: u64 = 1_048_576;

fn mac_inputs() -> MacSearchInputs {
    MacSearchInputs {
        budget_bytes: 100 * GIB,
        model_limit: LIMIT,
        instances: 1,
        resident_bytes: 60 * GIB,
        bytes_per_token: 64 * KIB,
        calibrated: 131_072,
    }
}

/// A guard that sees 60 GiB in use, 80 KiB per token and a 96 GiB limit.
fn guard_rejection(prompt_tokens: u64) -> GuardRejection {
    GuardRejection {
        aborted: false,
        estimated_bytes: Some(60 * GIB + 80 * KIB * prompt_tokens),
        limit_bytes: Some(96 * GIB),
        current_bytes: Some(60 * GIB),
        kv_bytes: Some(80 * KIB * prompt_tokens),
        ceiling_bytes: Some(100 * GIB),
        margin_bytes: Some(4 * GIB),
    }
}

fn always(_: u64) -> bool {
    true
}

#[test]
fn step_factors_round_down_to_the_granularity() {
    assert_eq!(step_down(655_360), 573_440);
    assert_eq!(step_down(454_656), 397_312);
    assert_eq!(step_down(4_096), 0);
    assert_eq!(step_up(655_360), 696_320);
    assert_eq!(step_up(131_072), 139_264);
}

#[test]
fn the_calibration_slope_comes_from_two_points_or_least_squares() {
    let point = |prompt_tokens, peak_bytes| CalibrationPoint {
        prompt_tokens,
        peak_bytes,
    };
    let estimate = 45 * KIB;
    // (peak₂ - peak₁) / 98,304.
    let two = [
        point(32_768, 62 * GIB + 32_768 * 50 * KIB),
        point(131_072, 62 * GIB + 131_072 * 50 * KIB),
    ];
    assert_eq!(plausible_bytes_per_token(&two, estimate), Some(50 * KIB));
    // A falling or flat peak, or a slope above four times the estimate, is
    // implausible.
    let falling = [point(32_768, 70 * GIB), point(131_072, 65 * GIB)];
    assert_eq!(plausible_bytes_per_token(&falling, estimate), None);
    let flat = [point(32_768, 70 * GIB), point(131_072, 70 * GIB)];
    assert_eq!(plausible_bytes_per_token(&flat, estimate), None);
    let steep = [
        point(32_768, 60 * GIB),
        point(131_072, 60 * GIB + 98_304 * 200 * KIB),
    ];
    assert_eq!(plausible_bytes_per_token(&steep, estimate), None);
    // A third point at 65,536 makes it a least-squares fit, which
    // smooths one noisy peak.
    let three = [
        point(32_768, 62 * GIB + 32_768 * 48 * KIB),
        point(65_536, 62 * GIB + 65_536 * 48 * KIB + GIB),
        point(131_072, 62 * GIB + 131_072 * 48 * KIB),
    ];
    let slope = plausible_bytes_per_token(&three, estimate).unwrap();
    assert!((44 * KIB..48 * KIB).contains(&slope), "{slope}");
    // One size alone has no slope.
    assert_eq!(
        plausible_bytes_per_token(&[point(32_768, 60 * GIB)], estimate),
        None
    );
}

#[test]
fn a_guard_rejection_gives_the_ceiling_its_own_numbers_allow_less_three_percent() {
    let prompt = 654_336;
    // 0.97 × 36 GiB / 80 KiB = 457,703 tokens.
    assert_eq!(
        guard_ceiling(&guard_rejection(prompt), prompt, 60 * GIB),
        Some(454_656)
    );
    // Without the current figure the guard's estimate less its KV figure
    // stands in, and without either the probe's resident footprint.
    let rejection = GuardRejection {
        current_bytes: None,
        ..guard_rejection(prompt)
    };
    assert_eq!(guard_ceiling(&rejection, prompt, 0), Some(454_656));
    let rejection = GuardRejection {
        current_bytes: None,
        kv_bytes: None,
        ..guard_rejection(prompt)
    };
    assert_eq!(guard_ceiling(&rejection, prompt, 60 * GIB), Some(454_656));
    // Without the estimate or the limit there is nothing to derive.
    let rejection = GuardRejection {
        limit_bytes: None,
        ..guard_rejection(prompt)
    };
    assert_eq!(guard_ceiling(&rejection, prompt, 60 * GIB), None);
}

#[test]
fn a_mac_search_predicts_from_the_budget_resident_footprint_and_slope() {
    let search = MacSearch::new(mac_inputs());
    // (100 GiB - 60 GiB) / 64 KiB.
    assert_eq!(search.predicted(), 655_360);
    assert_eq!(search.candidate(), Some(655_360));
    // Two instances share the budget, each with every instance busy.
    let two = MacSearch::new(MacSearchInputs {
        budget_bytes: 200 * GIB,
        instances: 2,
        resident_bytes: 120 * GIB,
        ..mac_inputs()
    });
    assert_eq!(two.predicted(), 655_360);
    // A prediction at the calibrated size leaves nothing to validate.
    let tight = MacSearch::new(MacSearchInputs {
        resident_bytes: 95 * GIB,
        ..mac_inputs()
    });
    assert_eq!(tight.candidate(), None);
    let result = tight.result();
    assert_eq!(result.context_tokens, 131_072);
    assert!(!result.validated);
    assert!(
        result.limited_by.contains("not above"),
        "{}",
        result.limited_by
    );
}

#[test]
fn a_mac_guard_rejection_retries_at_the_guard_derived_ceiling() {
    let mut search = MacSearch::new(mac_inputs());
    let prompt = 655_360 - VALIDATION_MARGIN_TOKENS;
    search.record(
        MacValidation::GuardRejected {
            rejection: guard_rejection(prompt),
            prompt_tokens: prompt,
        },
        always,
    );
    assert_eq!(search.candidate(), Some(454_656));
    search.record(
        MacValidation::Passed {
            peak_bytes: Some(95 * GIB),
        },
        always,
    );
    // 95 GiB is past 85% of B, so no step up.
    assert_eq!(search.candidate(), None);
    let result = search.result();
    assert_eq!(result.context_tokens, 454_656);
    assert!(result.validated);
    assert_eq!(result.limited_by, "guard admission at probe-time memory");
    assert_eq!(search.validations(), 2);
}

#[test]
fn a_guard_rejection_without_numbers_or_above_the_candidate_steps_down() {
    let mut search = MacSearch::new(mac_inputs());
    search.record(
        MacValidation::GuardRejected {
            rejection: GuardRejection::default(),
            prompt_tokens: 654_336,
        },
        always,
    );
    assert_eq!(search.candidate(), Some(573_440));
    // A guard whose numbers allow more than was refused cannot be right.
    let generous = GuardRejection {
        limit_bytes: Some(200 * GIB),
        ..guard_rejection(569_344)
    };
    search.record(
        MacValidation::GuardRejected {
            rejection: generous,
            prompt_tokens: 569_344,
        },
        always,
    );
    assert_eq!(search.candidate(), Some(step_down(573_440)));
}

#[test]
fn a_mac_contract_abort_steps_down_to_seven_eighths() {
    let mut search = MacSearch::new(mac_inputs());
    search.record(MacValidation::ContractAbort, always);
    assert_eq!(search.candidate(), Some(573_440));
    search.record(
        MacValidation::Passed {
            peak_bytes: Some(80 * GIB),
        },
        always,
    );
    // The pass is below a failure, so it does not step up into it again.
    let result = search.result();
    assert_eq!(result.context_tokens, 573_440);
    assert_eq!(
        result.limited_by,
        "the resource contract stopped 655,360 tokens"
    );
    // Recall failures and slow decode step down the same way.
    for failure in [MacValidation::RecallFailed, MacValidation::DecodeSlow] {
        let mut search = MacSearch::new(mac_inputs());
        search.record(failure, always);
        assert_eq!(search.candidate(), Some(573_440));
    }
}

#[test]
fn three_mac_failures_fall_back_to_the_calibration_size() {
    let mut search = MacSearch::new(mac_inputs());
    let prompt = 655_360 - VALIDATION_MARGIN_TOKENS;
    search.record(
        MacValidation::GuardRejected {
            rejection: guard_rejection(prompt),
            prompt_tokens: prompt,
        },
        always,
    );
    search.record(MacValidation::ContractAbort, always);
    assert_eq!(search.candidate(), Some(397_312));
    search.record(MacValidation::RecallFailed, always);
    assert_eq!(search.candidate(), None);
    assert_eq!(search.validations(), MAX_MAC_VALIDATIONS);
    let result = search.result();
    assert_eq!(result.context_tokens, 131_072);
    assert!(!result.validated);
    assert!(result.limited_by.starts_with("validation failures"));
    assert_eq!(search.validated(), None);
    // Step-downs never go to or below the calibrated size.
    let mut search = MacSearch::new(MacSearchInputs {
        resident_bytes: 91 * GIB,
        ..mac_inputs()
    });
    assert_eq!(search.candidate(), Some(147_456));
    search.record(MacValidation::ContractAbort, always);
    assert_eq!(search.candidate(), None);
}

#[test]
fn a_mac_pass_well_inside_the_budget_steps_up_once_when_time_allows() {
    let mut search = MacSearch::new(mac_inputs());
    let mut asked = Vec::new();
    search.record(
        MacValidation::Passed {
            peak_bytes: Some(80 * GIB),
        },
        |context| {
            asked.push(context);
            true
        },
    );
    assert_eq!(asked, [696_320]);
    assert_eq!(search.candidate(), Some(696_320));
    assert!(search.stepping_up());
    search.record(
        MacValidation::Passed {
            peak_bytes: Some(84 * GIB),
        },
        always,
    );
    // One step up only.
    assert_eq!(search.candidate(), None);
    assert_eq!(search.result().context_tokens, 696_320);
    assert_eq!(search.result().limited_by, "the memory budget B");

    // A failed step up ends the search at the pass below it.
    let mut search = MacSearch::new(mac_inputs());
    search.record(
        MacValidation::Passed {
            peak_bytes: Some(80 * GIB),
        },
        always,
    );
    search.record(MacValidation::ContractAbort, always);
    assert_eq!(search.candidate(), None);
    let result = search.result();
    assert_eq!(result.context_tokens, 655_360);
    assert_eq!(
        result.limited_by,
        "the resource contract stopped 696,320 tokens"
    );

    // Past the soft budget, at a peak above 85% of B, without a peak
    // reading or at the model limit, it does not step up.
    for (inputs, peak, allowed) in [
        (mac_inputs(), Some(80 * GIB), false),
        (mac_inputs(), Some(86 * GIB), true),
        (mac_inputs(), None, true),
        (
            MacSearchInputs {
                model_limit: 262_144,
                ..mac_inputs()
            },
            Some(70 * GIB),
            true,
        ),
    ] {
        let mut search = MacSearch::new(inputs);
        search.record(MacValidation::Passed { peak_bytes: peak }, |_| allowed);
        assert_eq!(search.candidate(), None, "{peak:?} {allowed}");
    }
    let mut limited = MacSearch::new(MacSearchInputs {
        model_limit: 262_144,
        ..mac_inputs()
    });
    limited.record(
        MacValidation::Passed {
            peak_bytes: Some(70 * GIB),
        },
        always,
    );
    assert_eq!(limited.result().limited_by, "the model limit");
}

fn q3() -> VramModel {
    let tier = *linux_ladder(&MODEL_CATALOG[0])
        .iter()
        .find(|tier| tier.id == "Q3_K_M")
        .unwrap();
    VramModel::for_tier(&tier, ProjectorPlacement::Pinned, QWEN4_B13085_OVERHEAD).unwrap()
}

/// `memory.free` of the idle RTX 4090 in the qualification.
const QUALIFIED_FREE: u64 = 24_066 * MIB;

fn linux_inputs() -> LinuxSearchInputs {
    LinuxSearchInputs {
        model: q3(),
        free_bytes: QUALIFIED_FREE,
        model_limit: LIMIT,
    }
}

/// A GPU whose worker really needs `percent` of the planning prediction.
/// A load that does not fit fails to allocate, as it does with fit off.
fn gpu(percent: u64) -> impl Fn(u64) -> LinuxLoad {
    move |context| {
        let vram = q3().predict(context) / 100 * percent;
        if vram > QUALIFIED_FREE {
            LinuxLoad::Failed
        } else {
            LinuxLoad::Measured {
                vram_bytes: vram,
                free_bytes: QUALIFIED_FREE - vram,
            }
        }
    }
}

/// Run the search loads, returning each load's context and purpose and
/// whether it passed.
fn search_loads(
    search: &mut LinuxSearch,
    gpu: &impl Fn(u64) -> LinuxLoad,
) -> Vec<(u64, LoadPurpose, bool)> {
    let mut loads = Vec::new();
    while let Some((context, purpose)) = search.next_load() {
        let passed = search.record_load(gpu(context));
        loads.push((context, purpose, passed));
        assert!(loads.len() <= MAX_LINUX_LOADS as usize);
    }
    loads
}

#[test]
fn a_linux_search_on_the_qualification_coefficients_loads_once_at_184_320() {
    let mut search = LinuxSearch::new(linux_inputs());
    let loads = search_loads(&mut search, &gpu(100));
    // 184,320 leaves about 1,122 MiB free, 66 MiB past the reserve and
    // creep: less than the 108 MiB of one more step, so it never tries
    // the 188,416 that failed in the qualification.
    assert_eq!(loads, [(184_320, LoadPurpose::Ceiling, true)]);
    assert_eq!(search.validation(), Some(184_320));
    search.record_validation(184_320, true);
    assert_eq!(search.validation(), None);
    let result = search.result().unwrap();
    assert_eq!(result.context_tokens, 184_320);
    assert_eq!(result.vram_bytes, Some(q3().predict(184_320) / 100 * 100));
    assert!(result.limited_by.starts_with("GPU memory: 1,122 MiB free"));
}

#[test]
fn optimistic_coefficients_fail_a_load_then_refit_and_converge_within_four_loads() {
    let mut search = LinuxSearch::new(linux_inputs());
    let truth = gpu(105);
    let loads = search_loads(&mut search, &truth);
    assert_eq!(loads[0], (184_320, LoadPurpose::Ceiling, false));
    assert_eq!(truth(184_320), LinuxLoad::Failed);
    assert!(
        loads
            .iter()
            .any(|(context, purpose, _)| *context == SECOND_POINT_TOKENS
                && *purpose == LoadPurpose::SecondPoint)
    );
    assert!(loads.len() <= MAX_LINUX_LOADS as usize);
    let (last, _, passed) = *loads.last().unwrap();
    assert!(passed);
    // The refit line lands on the real ceiling.
    let real = largest_context(LIMIT, |context| {
        q3().predict(context) / 100 * 105 <= available_vram(QUALIFIED_FREE)
    })
    .unwrap();
    assert_eq!(last, real);
    assert_eq!(search.validation(), Some(real));
    // The measured points are what a resumed run starts from.
    let resumed = LinuxSearch::resume(linux_inputs(), search.points());
    assert_eq!(resumed.next_load(), Some((real, LoadPurpose::Ceiling)));
}

#[test]
fn pessimistic_coefficients_step_up_exactly_once() {
    let mut search = LinuxSearch::new(linux_inputs());
    let loads = search_loads(&mut search, &gpu(95));
    assert_eq!(loads.len(), 2);
    assert_eq!(loads[0], (184_320, LoadPurpose::Ceiling, true));
    let (up, purpose, passed) = loads[1];
    assert_eq!(purpose, LoadPurpose::StepUp);
    assert!(passed);
    assert_eq!(up, 229_376);
    assert_eq!(search.validation(), Some(229_376));
}

#[test]
fn a_failed_linux_validation_steps_down_4_096_tokens_once() {
    let mut search = LinuxSearch::new(linux_inputs());
    search_loads(&mut search, &gpu(100));
    search.record_validation(184_320, false);
    assert_eq!(search.validation(), Some(180_224));
    assert!(search.record_validation_load(180_224, gpu(100)(180_224)));
    search.record_validation(180_224, true);
    let result = search.result().unwrap();
    assert_eq!(result.context_tokens, 180_224);
    assert_eq!(result.limited_by, "validation failed at 184,320 tokens");

    // A second failure ends the run without a result.
    let mut search = LinuxSearch::new(linux_inputs());
    search_loads(&mut search, &gpu(100));
    search.record_validation(184_320, false);
    search.record_validation(180_224, false);
    assert_eq!(search.validation(), None);
    assert_eq!(search.result(), None);
    assert!(search.failure().starts_with("validation failed at 184,320"));
}

#[test]
fn a_gpu_too_small_for_the_minimum_never_loads() {
    let search = LinuxSearch::new(LinuxSearchInputs {
        free_bytes: q3().predict(20_480) + 1_056 * MIB,
        ..linux_inputs()
    });
    assert_eq!(search.next_load(), None);
    assert_eq!(search.validation(), None);
    assert_eq!(
        search.failure(),
        "needs at least 32,768 tokens of context; this GPU fits 20,480"
    );
}

#[test]
fn deep_decode_must_keep_three_quarters_of_shallow_decode() {
    assert!(!decode_holds(100.0, 62.0));
    assert!(decode_holds(100.0, 84.0));
    assert!(decode_holds(100.0, 75.0));
    assert!(!decode_holds(0.0, 84.0));
    assert!(!decode_holds(f64::NAN, 84.0));
}

#[test]
fn a_cold_page_cache_shows_in_the_plan_line_and_its_time() {
    let search = LinuxSearch::new(linux_inputs());
    let costs = LoadCosts::default();
    let cold = LoadPrediction {
        file_bytes: 18_500_000_000,
        resident_bytes: Some(0),
        unknown: None,
    };
    let plan = LinuxPlan::new(&search, &cold, &costs, Some(3 * GIB));
    assert_eq!(plan.start_tokens, Some(184_320));
    assert_eq!(plan.first_load, PredictedLoad::Cold);
    assert_eq!(plan.planned_loads, Duration::from_secs(95));
    let line = plan.line();
    assert!(line.starts_with("Load at 184,320 tokens: 22,944 MiB predicted of 23,010 MiB"));
    assert!(
        line.contains("read up to 18.5 GB from disk (about 90 s)"),
        "{line}"
    );
    assert!(line.contains("The last cold load pushed 3.0 GiB to swap."));

    let warm = LoadPrediction {
        resident_bytes: Some(18_500_000_000),
        ..cold
    };
    let plan = LinuxPlan::new(&search, &warm, &costs, None);
    assert_eq!(plan.notice, None);
    assert_eq!(plan.planned_loads, Duration::from_secs(10));
}

#[test]
fn measured_points_refit_only_past_three_percent() {
    let model = q3();
    let point = |context: u64, percent: u64| VramPoint {
        context_tokens: context,
        bytes: model.predict(context) / 100 * percent,
    };
    // One point within 3% moves the prediction by its error.
    let search = LinuxSearch::resume(linux_inputs(), &[point(184_320, 101)]);
    let error = model.predict(184_320) / 100 * 101 - model.predict(184_320);
    assert_eq!(search.predict(131_072), model.predict(131_072) + error);
    // Two points in the linear range give a line.
    let search = LinuxSearch::resume(linux_inputs(), &[point(65_536, 105), point(159_744, 105)]);
    let predicted = search.predict(143_360);
    let real = model.predict(143_360) / 100 * 105;
    assert!(predicted.abs_diff(real) < MIB, "{predicted} {real}");
}
