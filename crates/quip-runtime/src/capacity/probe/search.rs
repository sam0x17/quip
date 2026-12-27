//! Where a capacity probe loads and validates next, from what its earlier
//! steps measured.
//!
//! Both searches are pure: they take measurements and say what to try
//! next, and the [measurement drivers](super::measure) run the steps.
//!
//! - [`MacSearch`]: from the resident footprint `R` and the per-token cost
//!   `s` of two calibrations, predict the context the budget `B` holds and
//!   validate it. A guard refusal moves to the ceiling the guard's own
//!   numbers allow, less 3%. A resource contract abort, a recall failure or
//!   slow decode steps down to seven eighths. When the engine exceeded
//!   `B`, first scale the candidate to the memory its load left free.
//!   A pass well inside `B` steps up once by 6.25% when time allows. After three
//!   validations without a pass, the largest calibration that passed
//!   stands. An explicit [refinement](MacSearch::refine) instead bisects
//!   the remaining interval down to one 4,096-token step.
//! - [`LinuxSearch`]: start at the VRAM model's predicted ceiling. A load
//!   that fails or leaves less than the reserve free corrects the model,
//!   from two measured points when a measurement missed the prediction by
//!   more than 3%, and a pass with room for at least one more step of
//!   context steps up once. At most four loads search, and the validation
//!   steps down 4,096 tokens once. A split across several GPUs keeps a
//!   track per GPU, each corrected from its own measurements: the ceiling
//!   is the largest context every GPU holds, a pass needs the reserve free
//!   on each, and the GPU that binds sets the step.

mod linux;
mod mac;
#[cfg(test)]
mod tests;

pub use linux::{
    ASSUMED_OPTIMISM_PERCENT, DECODE_RATIO_PERCENT, DeviceReading, DeviceTrack, LinuxLoad,
    LinuxPlan, LinuxResult, LinuxSearch, LinuxSearchInputs, LoadPurpose, MAX_LINUX_LOADS,
    MAX_LINUX_VALIDATIONS, REFIT_ERROR_PERCENT, SECOND_POINT_TOKENS, decode_holds,
};
pub use mac::{
    GUARD_BACKOFF_PERCENT, IMPLAUSIBLE_SLOPE_FACTOR, MAC_CALIBRATION_TOKENS, MAC_DECODE_FLOOR,
    MAC_EXTRA_CALIBRATION_TOKENS, MAX_MAC_REFINED_VALIDATIONS, MAX_MAC_VALIDATIONS, MacResult,
    MacSearch, MacSearchInputs, MacValidation, STEP_UP_PEAK_PERCENT, guard_ceiling,
    plausible_bytes_per_token, step_down, step_up,
};

/// A validation prompt leaves this many tokens of its context for the
/// output: it is `C - 1,024` tokens.
pub const VALIDATION_MARGIN_TOKENS: u64 = 1_024;
/// The probe algorithm and constants version a receipt's method and a
/// report name.
pub const PROBE_VERSION: u32 = 1;
