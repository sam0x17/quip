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
struct StreamingEngines(MacEngines, OpenAiProvider);
struct StreamingOracle(MacSession, OpenAiProvider);

impl ProbeEngines for StreamingEngines {
    type Session = RecallSession<StreamingOracle>;

    async fn start(
        &mut self,
        spec: EngineSpec,
    ) -> Result<StartedEngine<Self::Session>, OracleError> {
        let started = self.0.start(spec).await?;
        Ok(StartedEngine {
            session: RecallSession::new(
                StreamingOracle(started.session, self.1.clone()),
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
        self.0.stop().await;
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
    let (_root, state) = state();
    let instances = InstancePolicy::Pinned(1);
    let request = request("live-probe", mac_target(instances, None));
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
    let mut measurement = MacMeasurement::new(
        StreamingEngines(MacEngines(world.clone()), provider),
        MacSampler(world.clone()),
        clock,
        MacProbeInputs {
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

        // The backend skips the final progress sample.
        stream.write_all(first.as_bytes()).await.unwrap();
        updates.changed().await.unwrap();
        let reply = handle.run().progress.unwrap();
        assert_eq!(reply.detail, "Checking reply");
        assert!(reply.prefill.is_none() && reply.eta_seconds.is_none());

        handle.stop(ProbeStop::Cancel);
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
