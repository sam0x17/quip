//! Display-only forecasts. Follow a copy of the real candidate search
//! so a retry reflects the current context, rounding and attempt limit.

use super::*;

impl<E, S> MacMeasurement<E, S>
where
    E: ProbeEngines,
    S: ProbeSampler<Sample = MacSample> + 'static,
{
    fn load_seconds(&self) -> u64 {
        self.state
            .steps
            .iter()
            .rev()
            .find(|step| {
                step.kind == ProbeStepKind::Load && step.outcome == ProbeStepOutcome::Passed
            })
            .and_then(|step| step.duration_ms)
            .map_or(30, |ms| ms.div_ceil(1000))
    }

    /// Price successive reserve misses with the search's actual rounding,
    /// stopping rules and count. Budget decisions still use validation_time.
    fn price_retries(
        &self,
        eta: &mut ProbeEstimate,
        search: &MacSearch,
        fallback: Option<u64>,
    ) -> Option<u64> {
        let mut scenario = search.clone();
        let mut last = None;
        while scenario.candidate().is_some() {
            scenario.record(MacValidation::ContractAbort, |_| false);
            if let Some(next) = scenario.candidate() {
                last = Some(next.saturating_sub(VALIDATION_MARGIN_TOKENS));
                eta.retries.add(
                    next.saturating_sub(VALIDATION_MARGIN_TOKENS),
                    self.load_seconds() + 10,
                );
            }
        }
        if search.validated().is_none()
            && let Some(tokens) = fallback
        {
            eta.retries.add(tokens, self.load_seconds() + 10);
            last = Some(tokens);
        }
        last
    }

    pub(super) fn forecast(
        &self,
        stage: MacStage<'_>,
        prompt: u64,
        budget: &TimeBudget,
        repeat: bool,
    ) -> ProbeEstimate {
        let mut eta = ProbeEstimate::new(
            prompt,
            self.state.prefill.max(1.0) as u64,
            budget.remaining(),
        );
        // Check the reply and return to the ordinary engine. A repeat
        // uses fresh markers, so don't count a shared prefix in its cost.
        eta.remaining.add(0, 10);
        let mut validated = prompt;
        let mut retry_prompt = None;
        match stage {
            MacStage::Calibration => {
                let limit = self
                    .inputs
                    .model_limit
                    .saturating_sub(VALIDATION_MARGIN_TOKENS);
                let mut calibrated = prompt;
                for size in MAC_CALIBRATION_TOKENS {
                    if size > prompt && size <= limit && prompt != MAC_EXTRA_CALIBRATION_TOKENS {
                        eta.remaining.add(size, 10);
                    }
                    if size <= limit {
                        calibrated = calibrated.max(size);
                    }
                }
                let search = MacSearch::new(MacSearchInputs {
                    budget_bytes: self.state.budget_bytes,
                    model_limit: self.inputs.model_limit,
                    instances: self.state.instances,
                    resident_bytes: self.state.resident_bytes.unwrap_or_else(|| {
                        self.inputs
                            .estimate
                            .resident_bytes
                            .saturating_mul(u64::from(self.state.instances))
                    }),
                    bytes_per_token: self.inputs.estimate.bytes_per_token,
                    calibrated,
                });
                validated = calibrated;
                if let Some(context) = search.candidate() {
                    validated = context.saturating_sub(VALIDATION_MARGIN_TOKENS);
                    eta.remaining.add(validated, 10);
                    retry_prompt = self.price_retries(&mut eta, &search, None);
                }
            }
            MacStage::Search(search, fallback) => {
                retry_prompt = self.price_retries(&mut eta, search, fallback);
            }
            MacStage::Fallback(sizes) => {
                retry_prompt = sizes.last().copied();
                for size in sizes {
                    eta.retries.add(*size, self.load_seconds() + 10);
                }
            }
            MacStage::Single => {}
        }
        // A single check may repeat on a recall miss. For the sizing
        // search, show the remaining smaller checks, not a second
        // full-size prompt after the final sizing attempt.
        if !repeat && matches!(stage, MacStage::Single) {
            eta.retries.add(prompt, 10);
        }
        if self.inputs.include_offload && !self.state.offload {
            eta.compare_ssd(
                validated,
                retry_prompt.unwrap_or(validated),
                self.load_seconds() + 10,
                budget.soft_remaining(),
                |tokens| self.comparison_time(tokens.saturating_add(VALIDATION_MARGIN_TOKENS)),
            );
        }
        eta
    }

    pub(super) fn loading(&self, eta: ProbeEstimate) -> ProbeEstimate {
        eta.loading(self.load_seconds())
    }
}
