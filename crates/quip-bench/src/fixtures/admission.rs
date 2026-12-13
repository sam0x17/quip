//! The build-time admission check (performance design 4.3.5).
//!
//! A fixture a turn scenario runs on must hold a context the daemon would
//! send without compacting first. The check runs the daemon's own path on
//! the built journal: `quip_runtime::bench::journal`, then
//! `quip_agent::executor::load_context` on the target branch,
//! `context_costs` with the conservative Qwen image profile and the local
//! estimator, and
//! `bridge::prepare_request`. Each must succeed, and the target's nominal
//! active tokens plus the fixed costs must stay at least
//! [`MARGIN_PERCENT`]% below the automatic compaction trigger of the window
//! the scenario passes with `--context-tokens` (see [`window`]).
//!
//! The check measures the unmarked request. It prepares it with
//! `RequestOptions::default()`, which puts no delimiters around data, and the
//! fixture's system prompt has no `untrusted_data` section, while the
//! daemon's default `[security]` (`untrusted_content = "mark"`) adds both. So
//! the margin does not include the default defenses' overhead.

use crate::{
    Error,
    synth::{MODEL_CONTEXT_TOKENS, Profile, Target},
};
use quip_agent::{
    bridge::{RequestOptions, prepare_request},
    compaction::CompactionPolicy,
    context::LocalEstimator,
    executor::{ImageSizes, context_costs, load_context},
};
use quip_models::vision::ImageTokenProfile;
use quip_store::BlobStore;
use serde::{Deserialize, Serialize};
use std::{fmt, path::Path};

/// The output reserve every turn scenario passes with `--output-tokens`.
pub const OUTPUT_TOKENS: u64 = 32_768;
/// How far below the compaction trigger an admitted context stays.
pub const MARGIN_PERCENT: u64 = 2;

/// The step of the check that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionCheck {
    /// The window and output reserve make no compaction policy.
    Policy,
    /// `load_context` could not project the target branch.
    LoadContext,
    /// `bridge::prepare_request` refused the projection.
    PrepareRequest,
    /// The context does not stay [`MARGIN_PERCENT`]% below the trigger.
    Trigger,
}

impl fmt::Display for AdmissionCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AdmissionCheck::Policy => "compaction policy",
            AdmissionCheck::LoadContext => "load_context",
            AdmissionCheck::PrepareRequest => "prepare_request",
            AdmissionCheck::Trigger => "compaction trigger",
        })
    }
}

/// What the check measured on an admitted fixture.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Admission {
    /// The window the check used, as `--context-tokens`.
    pub window: u64,
    /// The automatic compaction trigger of that window.
    pub trigger: u64,
    /// The most the context may hold: [`MARGIN_PERCENT`]% below `trigger`.
    pub limit: u64,
    /// The generator's nominal tokens of the target's active context.
    pub nominal_tokens: u64,
    /// The projection's system prompt and tool schema costs.
    pub fixed_tokens: u64,
    /// Messages in the projection, and in the request built from it.
    pub messages: usize,
    pub request_messages: usize,
}

impl Admission {
    /// Tokens left below the limit.
    pub fn margin(&self) -> u64 {
        self.limit
            .saturating_sub(self.nominal_tokens)
            .saturating_sub(self.fixed_tokens)
    }
}

/// Whether turn scenarios run on `profile`, so that its fixtures are
/// admitted when they are built.
pub fn runs_turns(profile: Profile) -> bool {
    matches!(
        profile,
        Profile::Tail | Profile::Small | Profile::Long | Profile::LongActive | Profile::Active(_)
    )
}

/// The window a fixture of `profile` is admitted against: `requested`, the
/// `--context-tokens` its turn scenarios pass, or by default the synthetic
/// model's window for the fixed profiles. `active@N` has no default, since
/// live mode runs it at the chat's own ceiling, which only the caller knows.
/// A profile no turn scenario runs on is never admitted and takes no window.
pub fn window(profile: Profile, requested: Option<u64>) -> Result<Option<u64>, Error> {
    match (runs_turns(profile), requested, profile) {
        (false, None, _) => Ok(None),
        (false, Some(_), _) => Err(Error::Fixture(format!(
            "no turn scenario runs on {profile}, so it is admitted against no window"
        ))),
        (true, Some(window), _) => Ok(Some(window)),
        (true, None, Profile::Active(_)) => Err(Error::Fixture(format!(
            "{profile} is admitted against the window its scenario passes with \
             --context-tokens; name it"
        ))),
        (true, None, _) => Ok(Some(MODEL_CONTEXT_TOKENS)),
    }
}

/// Runs the check on the journal and blobs in `state` for the target of
/// `profile` at `seed`, against a `window`-token context. A failure names
/// the profile, the seed, the check and, for the trigger, the margin.
pub fn admit(
    state: &Path,
    profile: Profile,
    seed: u64,
    target: &Target,
    window: u64,
) -> Result<Admission, Error> {
    let fail = |check: AdmissionCheck, detail: String| {
        Error::Fixture(format!(
            "{profile} seed {seed} fails admission at {check}: {detail}"
        ))
    };
    let policy = CompactionPolicy::for_capacity(window, OUTPUT_TOKENS)
        .map_err(|error| fail(AdmissionCheck::Policy, error.to_string()))?;
    let trigger = policy.trigger_tokens();
    let limit = trigger - trigger * MARGIN_PERCENT / 100;
    let blobs = BlobStore::open(state.join("blobs"))?;
    let options = RequestOptions::default();
    let (journal, thread) = quip_runtime::bench::journal(&state.join(super::JOURNAL))?;
    // A thread of its own, so a caller inside a Tokio runtime can build too.
    let loaded = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                Ok::<_, Error>(runtime.block_on(load_context(
                    journal.as_ref(),
                    target.branch_id,
                    &options,
                )))
            })
            .join()
            .map_err(|_| Error::Fixture("the admission check panicked".into()))
    })??;
    drop(journal);
    thread.join()?;
    let loaded = loaded.map_err(|error| fail(AdmissionCheck::LoadContext, error.to_string()))?;
    let projection = loaded.projection;
    // A local chat's estimator, as the executor sizes a local route.
    let costs = context_costs(
        &projection,
        &blobs,
        ImageTokenProfile::Qwen4Conservative,
        &LocalEstimator::new(options.replay_thinking),
        &mut ImageSizes::default(),
    );
    let request = prepare_request(&projection, &blobs, &options)
        .map_err(|error| fail(AdmissionCheck::PrepareRequest, error.to_string()))?;
    let admission = Admission {
        window,
        trigger,
        limit,
        nominal_tokens: target.active_tokens,
        fixed_tokens: costs.fixed.total(),
        messages: projection.messages.len(),
        request_messages: request.messages.len(),
    };
    let needed = admission.nominal_tokens + admission.fixed_tokens;
    if needed > limit {
        return Err(fail(
            AdmissionCheck::Trigger,
            format!(
                "{} nominal and {} fixed tokens exceed the limit of {limit}, {MARGIN_PERCENT}% \
                 below the {trigger}-token trigger of a {window}-token window, by {} tokens",
                admission.nominal_tokens,
                admission.fixed_tokens,
                needed - limit
            ),
        ));
    }
    Ok(admission)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_follow_the_scenarios_that_pass_them() {
        for profile in [
            Profile::Tail,
            Profile::Small,
            Profile::Long,
            Profile::LongActive,
        ] {
            assert!(runs_turns(profile));
            assert_eq!(window(profile, None).unwrap(), Some(MODEL_CONTEXT_TOKENS));
            assert_eq!(window(profile, Some(65_536)).unwrap(), Some(65_536));
        }
        for profile in [
            Profile::Tiny,
            Profile::Medium,
            Profile::Xl,
            Profile::HostHeavy,
            Profile::Host(20),
        ] {
            assert!(!runs_turns(profile));
            assert_eq!(window(profile, None).unwrap(), None);
            let error = window(profile, Some(MODEL_CONTEXT_TOKENS)).unwrap_err();
            assert!(error.to_string().contains("admitted against no window"));
        }
        // active@N runs at a live chat's ceiling, never at an implied one.
        assert!(runs_turns(Profile::Active(64_000)));
        let error = window(Profile::Active(64_000), None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("active@64000 is admitted against"),
            "{error}"
        );
        assert_eq!(
            window(Profile::Active(64_000), Some(32_768)).unwrap(),
            Some(32_768)
        );
        // long-active is sized to pass at the synthetic model's window.
        let policy = CompactionPolicy::for_capacity(MODEL_CONTEXT_TOKENS, OUTPUT_TOKENS).unwrap();
        let trigger = policy.trigger_tokens();
        assert_eq!(trigger, 983_040);
        assert!(
            Profile::LongActive.target_tokens().unwrap() < trigger - trigger * MARGIN_PERCENT / 100
        );
    }
}
