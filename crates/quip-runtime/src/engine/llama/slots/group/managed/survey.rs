//! One exclusive slot on one isolated router, before there is a
//! measured layout. No provider, queue or chat route leaves this module.
use super::*;
use crate::capacity::{
    ProbeDeviceMemory,
    probe::{
        Answer, Calibration, Markers, OracleError, RECALL_OUTPUT_TOKENS, RecallPrompt, RecallSpec,
        collect_observed,
    },
};
use crate::engine::state_error;

// Constructed only for a checked, idle endpoint here. Other users of
// Worker cannot use the calibration grant to bypass measured admission.
pub(in crate::engine) struct ProbeCard<'a>(&'a str);

impl ProbeCard<'_> {
    pub(in crate::engine) fn uuid(&self) -> &str {
        self.0
    }
}

pub(in crate::engine) struct Instrument {
    pending: Option<RecallPrompt>,
    provider: OpenAiProvider,
    route: Arc<dyn InferenceGate>,
    slots: FixedSlots,
    _lease: Box<dyn Send>,
}

impl LlamaEngine {
    pub(in crate::engine) async fn retire_probe(&mut self) {
        retire(self).await;
    }
}

impl LaunchFailure {
    pub(in crate::engine) fn retain_probe(self, engines: &mut Vec<LlamaEngine>) {
        if let Some(engine) = self.engine {
            engines.push(*engine);
        }
    }
}

impl Instrument {
    pub(in crate::engine) async fn attach(
        engine: &LlamaEngine,
        approved: Approval,
        reads: Arc<tokio::sync::RwLock<()>>,
        model: &str,
        output: u32,
        key: &str,
        uuid: &str,
    ) -> crate::Result<Self> {
        engine
            .gate
            .loader
            .survey_reads
            .set(reads)
            .map_err(|_| state_error("Already assigned."))?;
        let policy = Policy {
            stop: Cancellation::default(),
            approved,
            output,
            model: model.into(),
        };
        let endpoint = policy.endpoint(engine, key).map_err(state_error)?;
        engine
            .gate
            .loader
            .independent_gpu
            .set(uuid.into())
            .map_err(|_| state_error("Already assigned."))?;
        let _loading = engine.gate.acquire().map_err(state_error)?;
        let ids = [uuid.to_owned()];
        endpoint.check_placement(&ids).await.map_err(state_error)?;
        let worker = endpoint.checked(&ids).await.map_err(state_error)?;
        let (session, reservation, owner) = worker
            .reserve_probe(ProbeCard(uuid))
            .map_err(|_| state_error("The calibration slot is unavailable."))?;
        let (provider, route) = endpoint.pool.assigned_route(
            endpoint.provider.without_cache_store(),
            endpoint.residency,
            session,
            model.into(),
            Some(reservation),
        );
        let lease = route.acquire().map_err(state_error)?;
        route.pool().unwrap().prepare(session, true);
        route.check_dispatch().await.map_err(state_error)?;
        let slots = FixedSlots::bind(engine.gate.clone())
            .await
            .map_err(state_error)?;
        Ok(Self {
            pending: None,
            provider,
            route,
            slots,
            _lease: Box::new((lease, owner)),
        })
    }

    pub(in crate::engine) fn bind_review<F>(
        &self,
        review: impl Fn() -> F + Send + Sync + 'static,
    ) -> crate::Result<()>
    where
        F: std::future::Future<Output = bool> + Send + 'static,
    {
        self.slots
            .gate
            .slots
            .survey
            .set(Box::new(move || Box::pin(review())))
            .map_err(|_| state_error("A survey check is already attached."))
    }

    pub(in crate::engine) fn exit_signal(
        &self,
    ) -> crate::Result<crate::engine::llama::placement::WorkerExit> {
        self.slots
            .binding
            .identity
            .worker
            .exit_signal()
            .map_err(state_error)
    }

    pub(in crate::engine) fn pid(&self) -> u32 {
        self.slots.binding.identity.worker.pid
    }

    pub(in crate::engine) async fn memory(&mut self) -> crate::Result<ProbeDeviceMemory> {
        let worker = self.slots.binding.identity.worker;
        let sample = self
            .slots
            .gate
            .loader
            .probe_memory(worker, &self.slots.gate.slots)
            .await
            .ok_or_else(|| state_error("Missing calibration memory evidence."))?;
        self.slots.check(0).await.map_err(state_error)?;
        Ok(sample)
    }

    // This path takes only a filler seed. A normal user request cannot
    // be sent on the unqualified worker.
    pub(in crate::engine) async fn size(&mut self, seed: u64) -> crate::Result<()> {
        self.slots.check(0).await.map_err(state_error)?;
        let spec = RecallSpec {
            system: String::new(),
            tools: vec![],
            image: None,
            seed,
        };
        let pool = self.route.pool().unwrap();
        pool.begin_count();
        let sizing = async {
            let reviewed = self
                .slots
                .gate
                .slots
                .survey
                .get()
                .ok_or_else(|| state_error("A survey check is required."))?;
            let check = || async {
                if reviewed().await {
                    Ok(())
                } else {
                    Err(OracleError::Backend(
                        "The worker assignment changed during sizing.".into(),
                    ))
                }
            };
            let calibration = Calibration::measure_checked(
                &self.provider,
                &spec,
                crate::capacity::probe::RecallMode::Benchmark,
                check,
            )
            .await
            .map_err(state_error)?;
            RecallPrompt::build_checked(
                &self.provider,
                &spec,
                &calibration,
                Markers::random().map_err(state_error)?,
                ROOT_WINDOW - u64::from(RECALL_OUTPUT_TOKENS),
                check,
            )
            .await
            .map_err(state_error)
        }
        .await;
        pool.end_count(None);
        self.pending = Some(sizing?);
        Ok(())
    }

    pub(in crate::engine) async fn ask(&mut self) -> crate::Result<Answer> {
        self.ask_observed(|_| {}).await
    }

    pub(in crate::engine) async fn ask_observed(
        &mut self,
        text_delta: impl FnMut(std::time::Instant),
    ) -> crate::Result<Answer> {
        let prompt = self
            .pending
            .take()
            .ok_or_else(|| state_error("No pending recall sample."))?;
        let pool = self.route.pool().unwrap();
        pool.begin(prompt.counted_tokens(), u64::from(RECALL_OUTPUT_TOKENS))
            .map_err(state_error)?;
        let mut result = collect_observed(&self.provider, &prompt, text_delta).await;
        pool.end(result.as_mut().err());
        let answer = result.map_err(OracleError::from).map_err(state_error)?;
        if !answer.passed()
            || answer.output_tokens != Some(u64::from(RECALL_OUTPUT_TOKENS))
            || answer.decode_tokens_per_second().is_none()
        {
            return Err(state_error(
                "The recall sample was incomplete or inconsistent.",
            ));
        }
        Ok(answer)
    }
}
