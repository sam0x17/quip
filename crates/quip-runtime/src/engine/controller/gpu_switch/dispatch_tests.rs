//! A dispatch can span several HTTP exchanges. Only a known unsent one
//! may move to the next assignment when GPU limits change.

use super::*;
use crate::capacity::host::gpu::tests::SECOND;
use quip_agent::{
    bridge::ProviderSummarizer,
    compaction::{self, SummaryProvider, SummaryReasoning},
};
use quip_models::{
    CompletionRequest, LlamaSlot, OpenAiProvider, ProviderProfile, RequestMessage, StreamLimits,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

struct Admitted;
impl InferenceGate for Admitted {
    fn acquire(&self) -> std::result::Result<Box<dyn Send>, String> {
        Ok(Box::new(()))
    }
}

fn route(switch: &Arc<GpuSwitch>, owner: Owner) -> Arc<HealthGate> {
    Arc::new(HealthGate {
        shared_window: false,
        window: 262_144,
        gate: Arc::new(Admitted),
        health: None,
        promised: None,
        activity: Arc::default(),
        run: owner.1,
        order: switch.order(owner),
        redirected: Mutex::default(),
        claim: Arc::new(removal::Removals::default().claim("test")),
    })
}

#[tokio::test]
async fn retirement_preserves_a_proven_refusal_behind_a_cancellable_head() {
    struct Refused(std::sync::atomic::AtomicBool);
    impl InferenceGate for Refused {
        fn acquire(&self) -> std::result::Result<Box<dyn Send>, String> {
            Ok(Box::new(()))
        }

        fn reassign_refused(&self) -> Option<Box<dyn Send>> {
            self.0
                .swap(false, Ordering::AcqRel)
                .then(|| Box::new(()) as _)
        }
    }

    let switch = Arc::new(GpuSwitch::default());
    switch.state().ordinary = Some(budget_tests::launch());
    let older = (SessionId::new(), Some(RunId::new()));
    let younger = (SessionId::new(), None);
    let first = route(&switch, older);
    let mut second = route(&switch, younger);
    Arc::get_mut(&mut second).unwrap().gate = Arc::new(Refused(true.into()));
    first.activity.retiring.cancel();
    second.activity.retiring.cancel();
    // Retirement is never enough to classify a missing response.
    assert!(first.reassign_refused().is_none());
    let tail = second.reassign_refused().unwrap();
    assert!(second.reassign_refused().is_none());
    let head = first.reroute().await;
    // A concurrent GPU edit must share the same ticket for this route.
    exclude(&switch);
    let same = first.reroute().await;
    assert_eq!(switch.state().tickets.len(), 2);
    assert!(!switch.state().needs_read(&GpuChoice::All));
    switch.wake();
    assert!(switch.ahead(younger));
    drop(head);
    assert!(switch.ahead(younger));
    drop(same);
    assert!(!switch.ahead(younger));
    assert!(switch.ahead(older));
    drop(tail);
    assert!(!switch.has_tickets());
}

fn provider(listener: &TcpListener) -> OpenAiProvider {
    let url = format!("http://{}", listener.local_addr().unwrap());
    let config = EndpointConfig::new(&format!("{url}/generate"))
        .unwrap()
        .with_tokenizer_endpoint(&format!("{url}/count"))
        .unwrap();
    OpenAiProvider::new(
        config,
        ProviderProfile::qwen_llama_cpp("test"),
        StreamLimits::default(),
    )
    .unwrap()
}

fn request() -> CompletionRequest {
    CompletionRequest {
        messages: vec![RequestMessage::user("hello")],
        max_output_tokens: Some(64),
        ..Default::default()
    }
}

fn exclude(switch: &GpuSwitch) {
    assert!(switch.state().needs_read(&GpuChoice::listed([SECOND])));
    switch.wake();
}

async fn received(listener: &TcpListener, path: &str) -> TcpStream {
    let (socket, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(socket);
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
        if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(n.trim().parse::<usize>().unwrap());
        }
    }
    reader
        .read_exact(&mut vec![0; length.unwrap()])
        .await
        .unwrap();
    reader.into_inner()
}

async fn reply(mut socket: TcpStream, content: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

const RESPONSE: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

#[tokio::test]
async fn a_count_in_flight_finishes_but_the_following_generation_moves() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let switch = Arc::new(GpuSwitch::default());
        switch.state().ordinary = Some(budget_tests::launch());
        let root = tempfile::tempdir().unwrap();
        let store = crate::SettingsStore::open(root.path().join("settings")).unwrap();
        let initial = store.initialize(crate::Settings::default()).unwrap();
        switch.state().reader = Some(Arc::new(crate::engine::linux_managed::GpuChoiceReader::new(Some(store.clone()),GpuChoice::All)));
        let owner = (SessionId::new(), Some(RunId::new()));
        let gate = route(&switch, owner);
        let delayed = gate.protect(provider(&listener));
        let sibling = route(&switch, (SessionId::new(), None));
        let active = sibling.protect(provider(&listener));
        let started = tokio::spawn(async move { active.stream(request()).await });
        let mut stream = received(&listener, "/generate").await;
        let prefix = r#"data: {"choices":[{"index":0,"delta":{"content":"all "},"finish_reason":null}]}

"#;
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{prefix}",
            prefix.len() + RESPONSE.len()
        );
        stream.write_all(headers.as_bytes()).await.unwrap();
        let mut answer = started.await.unwrap().unwrap();
        while answer.partial().text.is_empty() {
            assert!(answer.next_event().await.unwrap().is_some());
        }
        assert_eq!(answer.partial().text, "all ");
        let counting = delayed.clone();
        let count = tokio::spawn(async move { counting.count_tokens(&request()).await });
        let waiting = received(&listener, "/count").await;
        // Do not tick the inventory watcher. The next dispatch must
        // observe a settings save while the count is in flight.
        let saved = store.set(&initial.stamp,"capacity.gpus",Some(&format!(r#"["{SECOND}"]"#))).unwrap();
        reply(
            waiting,
            "application/json",
            r#"{"object":"response.input_tokens","input_tokens":12}"#,
        )
        .await;
        assert_eq!(count.await.unwrap().unwrap().input_tokens, 12);
        assert!(gate.reassign_refused().is_none());
        assert_eq!(
            delayed
                .stream_with_progress(request(), |_| {})
                .await
                .unwrap_err()
                .kind,
            ErrorKind::Cancelled
        );
        let ticket = gate.reassign_refused().unwrap();
        assert!(gate.reassign_refused().is_none());
        assert_eq!(switch.state().priority_owner(), Some(owner));
        stream.write_all(RESPONSE.as_bytes()).await.unwrap();
        while answer.next_event().await.unwrap().is_some() {}
        assert_eq!(answer.into_result().unwrap().text, "all done");
        assert!(sibling.reassign_refused().is_none());
        drop((gate, delayed));
        store.set(&saved.stamp,"capacity.gpus",None).unwrap();
        assert!(!switch.state().needs_read(&GpuChoice::All));
        let next = route(&switch, owner);
        drop(ticket);
        assert!(!switch.has_tickets());
        let retry = next.protect(provider(&listener));
        let answer = tokio::spawn(async move { retry.complete(request()).await });
        reply(
            received(&listener, "/generate").await,
            "text/event-stream",
            RESPONSE,
        )
        .await;
        assert_eq!(answer.await.unwrap().unwrap().text, "done");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_lost_reply_does_not_authorize_reassignment_after_an_edit() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let switch = Arc::new(GpuSwitch::default());
        switch.state().ordinary = Some(budget_tests::launch());
        let gate = route(&switch, (SessionId::new(), None));
        let active = gate.protect(provider(&listener));
        let answer = tokio::spawn(async move { active.stream(request()).await });
        let stream = received(&listener, "/generate").await;
        exclude(&switch);
        gate.activity.retiring.cancel();
        drop(stream);
        assert_eq!(
            answer.await.unwrap().unwrap_err().kind,
            ErrorKind::Transport
        );
        assert!(gate.reassign_refused().is_none());
        assert!(!switch.has_tickets());
    })
    .await
    .unwrap();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn admitted_summary_chunks_keep_their_assignment_across_a_growth_deadline() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let switch = Arc::new(GpuSwitch::default());
        switch.state().ordinary = Some(budget_tests::launch());
        let manual = route(&switch, (SessionId::new(), None));
        let queued = route(&switch, (SessionId::new(), None));
        let at = Instant::now() + Duration::from_millis(250);
        for gate in [&manual, &queued] {
            *gate.order.as_ref().unwrap().recheck_at.lock().unwrap() = Some(at);
        }
        manual.check_dispatch().await.unwrap();
        let backend = manual.protect(provider(&listener)).into();
        let mut summary = ProviderSummarizer::new(&backend);
        for segment in ["first", "second"] {
            let chunk = summary.summarize(compaction::SummaryRequest {
                system_prompt: compaction::SUMMARY_SYSTEM,
                previous_summary: "",
                transcript_segment: segment,
                focus: None,
                max_output_tokens: 64,
                context_window: 262144,
                estimated_input_tokens: compaction::estimate_text(segment),
                reasoning: SummaryReasoning::Off,
                tools: &[],
            });
            let serve = async {
                let socket = received(&listener, "/generate").await;
                if segment == "first" {
                    tokio::time::sleep_until(at).await;
                }
                reply(socket, "text/event-stream", RESPONSE).await;
            };
            let (done, ()) = tokio::join!(chunk, serve);
            assert!(done.is_ok());
        }
        assert!(manual.reassign_refused().is_none());
        assert!(queued.check_dispatch().await.is_err());
        assert!(queued.reassign_before_send().is_some());
        exclude(&switch);
        assert!(manual.check_dispatch().await.is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn counts_and_summary_chunks_check_the_assignment_after_admission() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let switch = Arc::new(GpuSwitch::default());
    switch.state().ordinary = Some(budget_tests::launch());
    let count = route(&switch, (SessionId::new(), Some(RunId::new())));
    let manual = route(&switch, (SessionId::new(), None));
    count.check_dispatch().await.unwrap();
    manual.check_dispatch().await.unwrap();
    let provider = provider(&listener);
    let summary = manual.protect(provider.clone()).into();
    exclude(&switch);
    timeout(Duration::from_secs(2), async {
        let result = ProviderSummarizer::new(&summary)
            .summarize(compaction::SummaryRequest {
                system_prompt: compaction::SUMMARY_SYSTEM,
                previous_summary: "",
                transcript_segment: "hello",
                focus: None,
                max_output_tokens: 64,
                context_window: 262144,
                estimated_input_tokens: compaction::estimate_text("hello"),
                reasoning: SummaryReasoning::Off,
                tools: &[],
            })
            .await;
        assert!(matches!(result, Err(compaction::SummaryFailure::Cancelled)));
        let younger = manual.reassign_refused().unwrap();
        let delayed = count.protect(provider);
        assert_eq!(
            delayed.count_tokens(&request()).await.unwrap_err().kind,
            ErrorKind::Cancelled
        );
        // Falling back to an estimate must not mint a second ticket.
        assert_eq!(
            delayed.stream(request()).await.unwrap_err().kind,
            ErrorKind::Cancelled
        );
        let older = count.reassign_refused().unwrap();
        let owners = || {
            switch
                .state()
                .tickets
                .iter()
                .map(|(_, id, _)| *id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            owners(),
            [
                count.order.as_ref().unwrap().owner,
                manual.order.as_ref().unwrap().owner
            ]
        );
        drop(older);
        assert_eq!(owners(), [manual.order.as_ref().unwrap().owner]);
        drop(younger);
        assert!(!switch.has_tickets());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_last_fixed_slot_check_is_interruptible_and_rechecks_after_polling() {
    for held in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let switch = Arc::new(GpuSwitch::default());
        switch.state().ordinary = Some(budget_tests::launch());
        let gate = route(&switch, (SessionId::new(), None));
        let slot = provider(&listener).with_llama_slot_dispatch({
            let switch = switch.clone();
            move || {
                let switch = switch.clone();
                Ok(
                    LlamaSlot::new(0, 64, || panic!("excluded device cannot claim a stream"))
                        .with_worker_check(async move {
                            exclude(&switch);
                            if held {
                                std::future::pending::<()>().await;
                            }
                            Ok(())
                        }),
                )
            }
        });
        let result = timeout(Duration::from_secs(2), gate.protect(slot).stream(request()))
            .await
            .unwrap();
        assert_eq!(result.unwrap_err().kind, ErrorKind::Cancelled);
        let ticket = gate.reassign_refused().unwrap();
        assert!(gate.reassign_refused().is_none());
        drop(ticket);
        assert!(!switch.has_tickets());
    }
}
