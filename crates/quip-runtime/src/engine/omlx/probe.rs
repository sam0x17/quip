//! The oracle of a capacity probe's oMLX engine.
//!
//! oMLX loads the model on the first request, so a load is the first recall
//! prompt. After every response the oracle reads `/api/status`: a model the
//! backend unloaded under memory pressure fails the step however the response
//! ended. The memory guard's refusal of a prompt, which arrives within
//! seconds, becomes a [`GuardRejection`] with the guard's byte counts and the
//! figures of its message, from which the Mac search derives its next
//! candidate.

use super::{OmlxEngine, OmlxError, http::Control};
use crate::capacity::probe::{
    Answer, GuardRejection, Oracle, OracleError, RecallPrompt, collect_observed,
};
use quip_models::{EndpointConfig, ModelError, OpenAiProvider, ProviderProfile, StreamLimits};
use std::{
    net::SocketAddrV4,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const GIB: f64 = (1_u64 << 30) as f64;

/// What a probe load reported.
#[derive(Clone, Debug, PartialEq)]
pub struct OmlxLoad {
    /// From sending the first request, which loads the model, to the end of
    /// its response.
    pub load_time: Duration,
    /// oMLX's accounting of the loaded model's memory.
    pub model_bytes: u64,
    /// The ordinary probe records the dynamic ceiling after load. A rows
    /// probe also requires a positive reading within its staged budget.
    pub guard_ceiling_bytes: Option<u64>,
    pub warmup: Answer,
}

/// Every answer in one fixed-row check shares this low-water mark.
/// The configured ceiling is independent of the ordinary probe budget.
#[derive(Clone)]
pub(crate) struct RowGuard {
    staged: u64,
    lowest: Arc<AtomicU64>,
}

impl RowGuard {
    pub(crate) fn new(staged: u64, initial: u64) -> Self {
        Self {
            staged,
            lowest: Arc::new(AtomicU64::new(initial)),
        }
    }

    pub(crate) fn observe(&self, bytes: Option<u64>) -> Result<(), OracleError> {
        let Some(bytes) = bytes.filter(|bytes| (1..=self.staged).contains(bytes)) else {
            return Err(OracleError::Backend(
                "could not verify the Mac rows memory guard".into(),
            ));
        };
        self.lowest.fetch_min(bytes, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn staged(&self) -> u64 {
        self.staged
    }

    pub(crate) fn minimum(&self) -> u64 {
        self.lowest.load(Ordering::Relaxed)
    }
}

/// Loads a probe engine's model and sends it recall prompts.
#[derive(Clone)]
pub struct OmlxOracle {
    control: Control,
    pid: u32,
    provider: OpenAiProvider,
    pub(crate) row_guard: Option<RowGuard>,
}

impl OmlxOracle {
    /// The oracle of `engine`'s first model alias.
    pub fn new(engine: &OmlxEngine) -> Result<Self, OmlxError> {
        let state = &engine.admission.0;
        let alias = state
            .aliases
            .first()
            .ok_or(OmlxError::Invalid("oMLX engine has no model alias"))?;
        Self::with_control(
            state.address,
            &state.api_key,
            alias,
            engine.pid,
            engine.control.clone(),
        )
    }

    /// The oracle of the oMLX server listening on `address` as process
    /// `pid`, which serves `alias` and accepts `api_key`. Control requests
    /// confirm the listener belongs to `pid` before they send the key.
    pub fn connect(
        address: SocketAddrV4,
        api_key: &str,
        alias: &str,
        pid: u32,
    ) -> Result<Self, OmlxError> {
        Self::with_control(
            address,
            api_key,
            alias,
            pid,
            Control::new(address, api_key)?,
        )
    }

    fn with_control(
        address: SocketAddrV4,
        api_key: &str,
        alias: &str,
        pid: u32,
        control: Control,
    ) -> Result<Self, OmlxError> {
        let invalid = |_| OmlxError::Invalid("invalid oMLX probe endpoint");
        let endpoint = EndpointConfig::new(&format!("http://{address}/v1/chat/completions"))
            .map_err(invalid)?
            .with_api_key(api_key)
            .with_tokenizer_endpoint(&format!("http://{address}/v1/tokenize"))
            .map_err(invalid)?;
        Ok(Self {
            control,
            row_guard: None,
            pid,
            provider: OpenAiProvider::new(
                endpoint,
                ProviderProfile::managed_omlx(alias),
                StreamLimits::default(),
            )
            .map_err(invalid)?,
        })
    }

    /// Require valid guard readings throughout a dedicated rows load,
    /// including the status reads after the warmup.
    pub fn with_row_guard(mut self, staged_bytes: u64) -> Self {
        self.row_guard = Some(RowGuard::new(staged_bytes, staged_bytes));
        self
    }

    async fn status(&self) -> Result<super::OmlxStatus, OracleError> {
        let (status, samples) = self
            .control
            .inspect_with_guards(self.pid, &crate::service::SystemCommandRunner)
            .await
            .map_err(|error| match error {
                OmlxError::Unreachable => OracleError::Disconnected,
                error => OracleError::Backend(error.to_string()),
            })?;
        if let Some(guard) = &self.row_guard {
            for bytes in samples {
                guard.observe(bytes)?;
            }
        }
        Ok(status)
    }
}

impl Oracle for OmlxOracle {
    type Load = OmlxLoad;

    fn provider(&self) -> &OpenAiProvider {
        &self.provider
    }

    /// Send `warmup`, which loads the model, and read oMLX's memory
    /// accounting and the guard's ceiling.
    async fn load(&mut self, warmup: &RecallPrompt) -> Result<OmlxLoad, OracleError> {
        let started = Instant::now();
        let warmup = self.ask(warmup).await?;
        let load_time = started.elapsed();
        let status = self.status().await?;
        let guard_ceiling_bytes = self
            .control
            .guard_ceiling(self.pid)
            .await
            .map_err(|error| OracleError::Backend(error.to_string()))?;
        let guard_ceiling_bytes = if let Some(guard) = &self.row_guard {
            guard.observe(guard_ceiling_bytes)?;
            Some(guard.minimum())
        } else {
            guard_ceiling_bytes
        };
        Ok(OmlxLoad {
            load_time,
            model_bytes: status.accounted_model_bytes,
            guard_ceiling_bytes,
            warmup,
        })
    }

    /// Send `prompt`. A guard refusal reports the guard's numbers, and a
    /// model unloaded by the time the response ends is an eviction.
    async fn ask(&mut self, prompt: &RecallPrompt) -> Result<Answer, OracleError> {
        let answer = self.collect(prompt, |_| {}).await?;
        if self.status().await?.loaded_models == 0 {
            return Err(OracleError::Evicted);
        }
        Ok(answer)
    }
}

impl OmlxOracle {
    async fn collect(
        &self,
        prompt: &RecallPrompt,
        text_delta: impl FnMut(Instant),
    ) -> Result<Answer, OracleError> {
        collect_observed(&self.provider, prompt, text_delta)
            .await
            .map_err(|error| match guard_rejection(&error) {
                Some(rejection) => OracleError::Guard(rejection),
                None => error.into(),
            })
    }

    /// Fixed rows are measured after warmup on a dedicated, single-model
    /// generation. Other rows in the batch may still be answering.
    async fn check_row_status(&self) -> Result<super::OmlxStatus, OracleError> {
        let status = self.status().await?;
        if status.discovered_models != 1 || status.loaded_models != 1 || status.loading_models != 0
        {
            return Err(OracleError::Backend(
                "expected one resident model during the Mac rows check".into(),
            ));
        }
        Ok(status)
    }

    // No prompt is in flight during inventory. The backend may still
    // have cache writes pending even when its request counters are zero.
    async fn check_idle_row_model(&self) -> Result<(), OracleError> {
        if !self.check_row_status().await?.is_idle() {
            return Err(OracleError::Backend(
                "unexpected requests during the Mac rows inventory".into(),
            ));
        }
        Ok(())
    }

    /// Bind both inventory reads to the process whose footprint is sampled.
    /// Check the authenticated listener on either side of the model list.
    pub(crate) async fn check_row_model(
        &self,
        sampled_pid: Option<u32>,
        alias: &str,
    ) -> Result<(), OracleError> {
        if self.pid == 0 || sampled_pid != Some(self.pid) || self.provider.profile().model != alias
        {
            return Err(OracleError::Backend(
                "the Mac rows check targets a different process or model".into(),
            ));
        }
        self.check_idle_row_model().await?;
        self.control
            .check_only_alias(alias)
            .await
            .map_err(|error| OracleError::Backend(error.to_string()))?;
        self.check_idle_row_model().await
    }

    /// Reuse the ordinary post-answer status request so the timed burst
    /// and its immediate refill stay adjacent.
    pub(crate) async fn ask_row(
        &self,
        prompt: &RecallPrompt,
        text_delta: impl FnMut(Instant),
    ) -> Result<Answer, OracleError> {
        let answer = self.collect(prompt, text_delta).await?;
        self.check_row_status().await?;
        Ok(answer)
    }
}

/// The guard's numbers from an oMLX memory guard refusal: its byte counts,
/// and the figures of a message such as "Prefill would require ~79.99 GB
/// peak (current 57.82 GB + KV+SDPA 22.17 GB) but the prefill limit is
/// 78.55 GB (dynamic ceiling 80.97 GB - safety margin 2.43 GB)", whose "GB"
/// are GiB.
pub(crate) fn guard_rejection(error: &ModelError) -> Option<GuardRejection> {
    let memory = *error.memory.as_deref()?;
    let figure = |label: &str| -> Option<u64> {
        let start = error.message.find(label)? + label.len();
        let rest = &error.message[start..];
        let end = rest
            .find(|character: char| !character.is_ascii_digit() && character != '.')
            .unwrap_or(rest.len());
        if !rest[end..].starts_with(" GB") {
            return None;
        }
        let gib: f64 = rest[..end].parse().ok()?;
        (gib.is_finite() && gib >= 0.0).then(|| (gib * GIB).round() as u64)
    };
    Some(GuardRejection {
        aborted: memory.aborted,
        estimated_bytes: memory.estimated_bytes,
        limit_bytes: memory.limit_bytes,
        current_bytes: figure("(current "),
        kv_bytes: figure("KV+SDPA "),
        ceiling_bytes: figure("dynamic ceiling "),
        margin_bytes: figure("safety margin "),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_models::{ErrorKind, MemoryRejection};

    fn gib(value: f64) -> Option<u64> {
        Some((value * GIB).round() as u64)
    }

    #[test]
    fn a_guard_refusal_keeps_its_byte_counts_and_message_figures() {
        // oMLX 0.8.5's refusal of the 2026-12-08 resident 1M-token attempt.
        let mut error = ModelError::new(
            ErrorKind::MemoryAdmission,
            "oMLX prefill memory guard rejected this prompt: Prefill would require ~79.99 GB \
             peak (current 57.82 GB + KV+SDPA 22.17 GB) but the prefill limit is 78.55 GB \
             (dynamic ceiling 80.97 GB - safety margin 2.43 GB).",
        );
        error.memory = Some(Box::new(MemoryRejection {
            aborted: false,
            estimated_bytes: Some(85_886_240_067),
            limit_bytes: Some(84_337_374_973),
        }));
        let rejection = guard_rejection(&error).unwrap();
        assert_eq!(
            rejection,
            GuardRejection {
                aborted: false,
                estimated_bytes: Some(85_886_240_067),
                limit_bytes: Some(84_337_374_973),
                current_bytes: gib(57.82),
                kv_bytes: gib(22.17),
                ceiling_bytes: gib(80.97),
                margin_bytes: gib(2.43),
            }
        );
        // The message's figures agree with the byte counts to a hundredth of
        // a GiB.
        let estimated = rejection.current_bytes.unwrap() + rejection.kv_bytes.unwrap();
        assert!(estimated.abs_diff(85_886_240_067) < (GIB / 100.0) as u64);
        let limit = rejection.ceiling_bytes.unwrap() - rejection.margin_bytes.unwrap();
        assert!(limit.abs_diff(84_337_374_973) < (GIB / 100.0) as u64);
        assert_eq!(
            OracleError::Guard(rejection).to_string(),
            "the backend's memory guard refused the prompt"
        );

        // An aborted prefill without figures keeps what it sent.
        let mut aborted = ModelError::new(
            ErrorKind::MemoryAdmission,
            "oMLX memory guard aborted this request mid-prefill",
        );
        aborted.memory = Some(Box::new(MemoryRejection {
            aborted: true,
            estimated_bytes: Some(90_000_000_000),
            limit_bytes: None,
        }));
        assert_eq!(
            guard_rejection(&aborted),
            Some(GuardRejection {
                aborted: true,
                estimated_bytes: Some(90_000_000_000),
                ..GuardRejection::default()
            })
        );

        // Other memory errors carry no guard numbers.
        let other = ModelError::new(ErrorKind::MemoryAdmission, "out of memory");
        assert_eq!(guard_rejection(&other), None);
        assert_eq!(
            OracleError::from(other),
            OracleError::OutOfMemory("during the response".into())
        );
    }
}
