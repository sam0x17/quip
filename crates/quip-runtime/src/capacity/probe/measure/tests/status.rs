//! Hold back every reply byte until the running probe reports real input
//! counts, then hold back the end of the stream until it clears them.

use super::*;
use crate::{
    capacity::probe::collect,
    engine::{ProbeHandle, ProbeStop},
};
use quip_models::{EndpointConfig, OpenAiProvider, ProviderProfile, StreamLimits};
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

async fn request_body(listener: &TcpListener, path: &str) -> (TcpStream, serde_json::Value) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.starts_with(&format!("POST {path} ")));
    let mut length = None;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.unwrap()];
    reader.read_exact(&mut body).await.unwrap();
    (reader.into_inner(), serde_json::from_slice(&body).unwrap())
}

/// Keep the simulated load and sampler, but size and stream the actual
/// calibration request through the provider.
struct StreamingEngines {
    engines: MacEngines,
    provider: OpenAiProvider,
    stopping: Option<tokio::sync::oneshot::Sender<()>>,
    resume: tokio::sync::oneshot::Receiver<()>,
}
struct StreamingOracle(MacSession, OpenAiProvider);

impl ProbeEngines for StreamingEngines {
    type Session = RecallSession<StreamingOracle>;

    async fn start(
        &mut self,
        spec: EngineSpec,
    ) -> Result<StartedEngine<Self::Session>, OracleError> {
        let started = self.engines.start(spec).await?;
        Ok(StartedEngine {
            session: RecallSession::new(
                StreamingOracle(started.session, self.provider.clone()),
                RecallSpec {
                    system: String::new(),
                    tools: Vec::new(),
                    seed: 1,
                    image: None,
                },
            ),
            identity: started.identity,
            processes: started.processes,
        })
    }

    async fn stop(&mut self) {
        self.stopping.take().unwrap().send(()).unwrap();
        (&mut self.resume).await.unwrap();
        self.engines.stop().await;
    }
}

impl Oracle for StreamingOracle {
    type Load = Loaded;

    fn provider(&self) -> &OpenAiProvider {
        &self.1
    }

    async fn load(&mut self, _: &RecallPrompt) -> Result<Loaded, OracleError> {
        self.0.load().await
    }

    async fn ask(&mut self, prompt: &RecallPrompt) -> Result<Answer, OracleError> {
        Ok(collect(self.provider(), prompt).await?)
    }
}

#[tokio::test]
async fn live_probe_status_tracks_input_until_the_first_reply_token() {
    streaming_status(true).await;
}

#[tokio::test]
async fn cancelling_during_prompt_processing_clears_the_estimate_before_shutdown() {
    streaming_status(false).await;
}

async fn streaming_status(reply: bool) {
    let (_root, state) = state();
    let instances = InstancePolicy::Pinned(1);
    let mut target = mac_target(instances, None);
    target.fallback = 262_144;
    let request = request("live-probe", target);
    let mut controller = ProbeController::new(&state, Production::default());
    let mut updates = controller.progress();
    let handle = ProbeHandle::for_test(&request, controller.progress());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = EndpointConfig::new(&format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    ))
    .unwrap()
    .with_tokenizer_endpoint(&format!(
        "http://{}/v1/tokenize",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let provider = OpenAiProvider::new(
        endpoint,
        ProviderProfile::qwen_omlx("local"),
        StreamLimits::default(),
    )
    .unwrap();
    let world = mac_probe(MacScript::default(), instances, false).world;
    let clock = lock(&world).clock.clone();
    let (stopping, stopped_reading) = tokio::sync::oneshot::channel();
    let (allow_stop, resume) = tokio::sync::oneshot::channel();
    let mut measurement = MacMeasurement::new(
        StreamingEngines {
            engines: MacEngines(world.clone()),
            provider,
            stopping: Some(stopping),
            resume,
        },
        MacSampler(world.clone()),
        clock,
        MacProbeInputs {
            os_reserve_percent: 25,
            context_pin: None,
            memory_bytes: lock(&world).script.memory_bytes,
            model_limit: MODEL_LIMIT,
            instances,
            estimate: QWEN4_MAC_INSTANCE_ESTIMATE,
            include_offload: false,
        },
    );

    let server = Box::pin(async {
        // Empty request, calibration sample, warmup and the measured prompt.
        for count in [1_024, 33_792, 2_048, 32_768] {
            let (mut stream, _) = request_body(&listener, "/v1/tokenize").await;
            let data = json!({"count":count, "tokens":vec![1; count]}).to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
                data.len()
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
        let (mut stream, body) = request_body(&listener, "/v1/chat/completions").await;
        assert_eq!(body["return_progress"], true);
        let progress = json!({
            "choices": [{"index":0, "delta":{"content":""}}],
            "prompt_progress":{"total":32768, "cache":8192, "processed":16384, "time_ms":10000}
        });
        let first = json!({"choices":[{"index":0,"delta":{"content":"Marker A"}}]});
        let progress = format!("data: {progress}\n\n");
        let first = format!("data: {first}\n\n");
        let len = progress.len() + first.len() + "data: [DONE]\n\n".len();
        let start = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{progress}"
        );
        stream.write_all(start.as_bytes()).await.unwrap();
        drop(updates.wait_for(|p| p.prefill.is_some()).await.unwrap());
        let reading = handle.run().progress.unwrap();
        let input = reading.prefill.unwrap();
        assert_eq!((input.processed, input.total), (16_384, 32_768));
        // 8,192 new tokens in ten seconds with twice that much still to read.
        assert_eq!(reading.eta_seconds.unwrap() + input.last_update_seconds, 20);
        let total = reading.probe_eta.unwrap();
        assert!(total.seconds > 20);
        assert!(total.with_retries_seconds >= total.seconds);

        if reply {
            // The backend skips the final progress sample.
            stream.write_all(first.as_bytes()).await.unwrap();
            updates.changed().await.unwrap();
            let reply = handle.run().progress.unwrap();
            assert_eq!(reply.detail, "Checking reply");
            assert!(reply.prefill.is_none() && reply.eta_seconds.is_none());
            assert!(reply.probe_eta.is_none());
        }
        handle.stop(ProbeStop::Cancel);
        stopped_reading.await.unwrap();
        let stopping = handle.run().progress.unwrap();
        assert_eq!(stopping.detail, "Stopping the probe engine");
        assert!(stopping.prefill.is_none());
        assert!(stopping.eta_seconds.is_none());
        assert!(stopping.probe_eta.is_none());
        assert!(stopping.notice.is_none());
        allow_stop.send(()).unwrap();
        assert_eq!(stream.read(&mut [0]).await.unwrap_or(0), 0);
    });

    // Keep the probe's large future out of the test harness's stack.
    let run = Box::pin(controller.run(request, &mut measurement));
    let (result, ()) = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        Box::pin(async { tokio::join!(run, server) }),
    )
    .await
    .expect("probe status timed out");
    assert_eq!(result.unwrap().phase, ProbePhase::Cancelled);
    assert!(handle.run().progress.is_none());
    assert!(current_receipt(&state, &mac_target(instances, None).profile).is_none());
}

fn slow_mac() -> MacScript {
    let mut script = MacScript {
        abort_above: Some(800_000),
        prefill: 1_400.0,
        ..MacScript::default()
    };
    script.resident =
        script.budget() - script.unloaded - 1_003_520 * script.calibration_bytes_per_token;
    script
}

#[tokio::test]
async fn a_slow_explicit_mac_resume_rechecks_and_still_advances() {
    let (_root, state) = state();
    let instances = InstancePolicy::Pinned(1);
    let target = mac_target(instances, None);
    for (id, compare, expected, best) in [
        (
            "initial",
            true,
            &[1_003_520, 876_544, 765_952, 819_200][..],
            765_952,
        ),
        (
            "resumed",
            false,
            &[765_952, 790_528, 802_816, 794_624][..],
            794_624,
        ),
        ("final", false, &[794_624, 798_720][..], 798_720),
    ] {
        let mut probe = mac_probe(slow_mac(), instances, compare);
        let run = probe_run(
            &state,
            Production::default(),
            request(id, target.clone()),
            &mut probe.measurement,
            None,
        )
        .await;
        assert_eq!(run.outcome.phase, ProbePhase::Applied);
        assert_eq!(validations(&probe.world), expected);
        assert_eq!(applied_receipt(&state, &target, 1).context_tokens, best);
        if !compare {
            let first = run
                .progress
                .iter()
                .find(|p| p.step.detail.starts_with("Validating "))
                .unwrap();
            assert!(
                first
                    .step
                    .notice
                    .as_deref()
                    .unwrap()
                    .contains("45-minute total limit")
            );
            let eta = first.probe_eta(first.step_started.unwrap()).unwrap();
            assert!(eta.seconds < 15 * 60);
            assert!((15 * 60..=45 * 60).contains(&eta.with_retries_seconds));
        }
    }
}

#[tokio::test]
async fn two_reserve_misses_shorten_the_remaining_probe_forecast() {
    let (_root, state) = state();
    let instances = InstancePolicy::Pinned(1);
    // An explicit SSD comparison retains the extended clock. After
    // both misses there is too little time left to compare.
    let mut probe = mac_probe(slow_mac(), instances, true);
    let run = probe_run(
        &state,
        Production::default(),
        request("long", mac_target(instances, None)),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied);
    let contexts = validations(&probe.world);
    assert_eq!(contexts, [1_003_520, 876_544, 765_952, 819_200]);
    // The next larger trial missed. Preserve the best pass and tell
    // the next run how much uncertainty remains.
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(report.decision.context_tokens, 765_952);
    assert!(
        report
            .decision
            .limited_by
            .contains("770,048 to 815,104 tokens untested")
    );
    let forecasts: Vec<_> = run
        .progress
        .iter()
        .filter(|p| p.step.detail.starts_with("Validating "))
        .map(|p| p.probe_eta(p.step_started.unwrap()).unwrap())
        .collect();
    assert_eq!(forecasts.len(), contexts.len());
    // Each forecast prices the actual upcoming depth. After two
    // failures, a pass allows the search to move up again.
    for (&context, eta) in contexts.iter().zip(&forecasts) {
        let seconds = (context - VALIDATION_MARGIN_TOKENS).div_ceil(1_400);
        assert!((seconds..=seconds + 60).contains(&eta.seconds), "{eta:?}");
        assert!(eta.with_retries_seconds >= eta.seconds, "{eta:?}");
    }
    assert!(forecasts[0].with_retries_seconds > forecasts[1].with_retries_seconds);
    assert!(forecasts[1].with_retries_seconds > forecasts[2].with_retries_seconds);
    assert!(forecasts[2].seconds < forecasts[3].seconds);
}

#[tokio::test]
async fn only_the_first_pass_leaves_time_for_the_optional_ssd_check() {
    let mut estimates = Vec::new();
    for comparison in [false, true] {
        let (_root, state) = state();
        let instances = InstancePolicy::Pinned(1);
        let mut script = MacScript {
            abort_above: Some(520_000),
            prefill: 1_500.0,
            ..MacScript::default()
        };
        script.resident =
            script.budget() - script.unloaded - 655_360 * script.calibration_bytes_per_token;
        let mut probe = mac_probe(script, instances, comparison);
        let run = probe_run(
            &state,
            Production::default(),
            request("comparison", mac_target(instances, None)),
            &mut probe.measurement,
            None,
        )
        .await;
        let validation = run
            .progress
            .iter()
            .find(|p| p.step.detail == "Validating 655,360 tokens")
            .unwrap();
        estimates.push(
            validation
                .probe_eta(validation.step_started.unwrap())
                .unwrap(),
        );
    }
    assert!(
        estimates[1].seconds > estimates[0].seconds + 400,
        "{estimates:?}"
    );
    // Only the extended measurement can complete both retries.
    assert_eq!(estimates[0].with_retries_seconds, estimates[0].seconds);
    assert!(estimates[1].with_retries_seconds > estimates[1].seconds);
}

#[tokio::test]
async fn linux_clears_the_previous_forecast_before_stopping() {
    let (_root, state) = state();
    let mut controller = ProbeController::new(&state, Production::default());
    let trial = request("cancel-validation", linux_target());
    let mut probe = linux_probe(LinuxScript {
        ask_twists: vec![(
            0,
            Twist {
                cancel: true,
                slow: Some(Duration::from_secs(5)),
            },
        )],
        ..Default::default()
    });
    lock(&probe.world).cancel = trial.cancel.clone();
    lock(&probe.world).check_stopping = Some(controller.progress());
    let outcome = controller.run(trial, &mut probe.measurement).await.unwrap();
    assert_eq!(outcome.phase, ProbePhase::Cancelled);
    assert!(lock(&probe.world).check_stopping.is_none());
}

#[tokio::test]
async fn live_speed_changes_ssd_cost_but_not_its_admission() {
    let (_root, state) = state();
    let instances = InstancePolicy::Pinned(1);
    let mut script = MacScript {
        prefill: 1_500.0,
        ..MacScript::default()
    };
    script.resident =
        script.budget() - script.unloaded - 655_360 * script.calibration_bytes_per_token;
    let mut probe = mac_probe(script, instances, true);
    let run = probe_run(
        &state,
        Production::default(),
        request("comparison", mac_target(instances, None)),
        &mut probe.measurement,
        None,
    )
    .await;
    let estimate = run
        .progress
        .iter()
        .find(|p| p.step.detail == "Validating 655,360 tokens")
        .unwrap()
        .step
        .estimate
        .unwrap();
    // The soft deadline precedes the hard one by 25 minutes. Admission
    // needs about 527 seconds after the current prompt and reply, based
    // on calibration at 1,500 tokens/s regardless of live throughput.
    let forecast = |soft: u64, speed: u64| {
        let elapsed = estimate.budget - Duration::from_secs(25 * 60 + soft);
        let reading = quip_models::PromptProgress {
            total: 600_000,
            cache: 0,
            processed: 600_000 - speed * 20,
            time_ms: (600_000 / speed - 20) * 1000,
        };
        estimate
            .at(elapsed, Some((reading, 20, 20)))
            .unwrap()
            .seconds
    };
    assert_eq!(forecast(450, 3_000), 30);
    assert_eq!(forecast(450, 1_000), 30);
    assert!(forecast(600, 1_000) > forecast(600, 3_000) + 400);
    assert!(forecast(600, 3_000) > 230);
}

#[tokio::test]
async fn explicit_resume_accounts_for_real_prefill_after_reusing_calibrations() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    let prior = measured_after_reserve_failures(&state, &target).await;
    let mut probe = mac_probe(
        MacScript {
            prefill: 950.0,
            ..MacScript::default()
        },
        target.instances,
        false,
    );
    let run = probe_run(
        &state,
        Production::default(),
        request("slower", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied);
    let trials = validations(&probe.world);
    assert_eq!(trials[0], prior.context_tokens);
    assert_eq!(trials[1], 475_136);
    assert!(
        applied_receipt(&state, &target, 1).context_tokens >= trials[1],
        "{trials:?}"
    );
}

#[tokio::test]
async fn explicit_resume_drops_the_previous_miss_after_more_memory_becomes_available() {
    let (_root, state) = state();
    let target = mac_target(InstancePolicy::Automatic { max: 1 }, None);
    measured_after_reserve_failures(&state, &target).await;
    let mut probe = mac_probe(
        MacScript {
            free_percent: 90,
            ..MacScript::default()
        },
        target.instances,
        false,
    );
    let run = probe_run(
        &state,
        Production::default(),
        request("roomier", target.clone()),
        &mut probe.measurement,
        None,
    )
    .await;
    assert_eq!(run.outcome.phase, ProbePhase::Applied);
    let trials = validations(&probe.world);
    assert!(trials[0] > 507_904, "{trials:?}");
    assert!(applied_receipt(&state, &target, 1).context_tokens > 507_904);
}
