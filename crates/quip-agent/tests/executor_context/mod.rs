//! The executor under the user's `[context]` overrides: configured budgets
//! kept when the backend reports a smaller window.

use super::*;
use quip_agent::compaction::ContextOverrides;

fn checkpoints(fixture: &Fixture) -> usize {
    fixture
        .history()
        .iter()
        .filter(|node| matches!(node.payload, NodePayload::Compaction { .. }))
        .count()
}

async fn run(fixture: &Fixture) -> TurnOutcome {
    tokio::time::timeout(
        Duration::from_secs(10),
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .unwrap()
    .unwrap()
}

/// Counts every request as `count` tokens in a `window`-token backend,
/// answers summary requests with a summary and the rest with an answer.
struct CountingServer {
    endpoint: EndpointConfig,
    requests: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}

impl CountingServer {
    async fn start(count: u64, window: u64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint = EndpointConfig::new(&format!("http://{address}/v1/chat/completions"))
            .unwrap()
            .with_tokenizer_endpoint(&format!("http://{address}/tokenize"))
            .unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (mut stream, request) = read_request(stream).await;
                let (content_type, bytes) = if request.get("add_generation_prompt").is_some() {
                    let body = json!({
                        "count": count,
                        "tokens": vec![1; count as usize],
                        "max_model_len": window,
                    });
                    ("application/json", body.to_string().into_bytes())
                } else if request.get("tools").is_none() {
                    (
                        "text/event-stream",
                        answer("Earlier turns were summarized.").bytes,
                    )
                } else {
                    (
                        "text/event-stream",
                        answer("Answered in the small window.").bytes,
                    )
                };
                recorded.lock().unwrap().push(request);
                stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).as_bytes()).await.unwrap();
                stream.write_all(&bytes).await.unwrap();
            }
        });
        Self {
            endpoint,
            requests,
            task,
        }
    }

    fn finish(self) -> Vec<Value> {
        self.task.abort();
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

#[tokio::test]
async fn a_configured_reserve_survives_the_backend_window_from_the_tokenizer() {
    // The configured profile is 1M tokens, but the backend reports 8,192.
    // There the automatic reserve is 2,048 tokens, so 7,000 counted tokens
    // are above the 6,144-token trigger; a configured 1,024-token reserve
    // moves the trigger to 7,168, and the request is sent as it is.
    for reserve in [None, Some(1_024)] {
        let server = CountingServer::start(7_000, 8_192).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        fixture.executor.policy = CompactionPolicy::for_capacity_with(
            1_048_576,
            32_768,
            ContextOverrides {
                reserve,
                ..ContextOverrides::default()
            },
        )
        .unwrap();
        fixture.append(NodePayload::Message(Message::text(
            Role::Assistant,
            "An earlier answer.",
        )));
        fixture.append(NodePayload::Message(Message::text(Role::User, "Continue.")));
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        let requests = server.finish();
        let summaries = requests
            .iter()
            .filter(|request| {
                request.get("add_generation_prompt").is_none() && request.get("tools").is_none()
            })
            .count();
        let generation = requests.last().unwrap();
        assert_eq!(generation["max_tokens"], 1_024, "the backend's window");
        if reserve.is_some() {
            assert_eq!((summaries, checkpoints(&fixture)), (0, 0));
            assert_eq!(requests.len(), 2, "one count and the request");
        } else {
            assert_eq!((summaries, checkpoints(&fixture)), (1, 1));
        }
    }
}
