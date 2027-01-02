//! The executor's spans for the performance trace (`quip_agent::perf`). The
//! sink is process-wide and every test in this binary runs an executor, so
//! the spans are recorded in a child process that runs only
//! [`recorded_spans`].

use super::retry_execution::{TestClock, enable_retry, unavailable};
use super::*;
use quip_agent::perf::{self, Kind, Span};

const CHILD: &str = "QUIP_PERF_SPANS_CHILD";
/// The sums inside a request, in the order they are numbered.
const SUMS: [Kind; 3] = [Kind::RequestSend, Kind::StreamCpu, Kind::Preview];

#[test]
fn spans_follow_each_run() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "perf_execution::recorded_spans",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("1 passed"), "{stdout}");
}

#[derive(Default)]
struct Recorded(Mutex<Vec<Span>>);

impl perf::SpanSink for Recorded {
    fn record(&self, span: &Span) {
        self.0.lock().unwrap().push(span.clone());
    }
}

impl Recorded {
    /// The spans recorded since the last call, in start order.
    fn take(&self) -> Vec<Span> {
        let mut spans = std::mem::take(&mut *self.0.lock().unwrap());
        spans.sort_by_key(|span| span.seq);
        spans
    }
}

/// A tokenizer reply that counts three tokens.
fn counted() -> Reply {
    Reply {
        bytes: json!({"count":3,"tokens":[1,2,3],"max_model_len":262_144})
            .to_string()
            .into_bytes(),
        hold_open: false,
        status: 200,
    }
}

fn kinds(spans: &[Span], parent: u64) -> Vec<Kind> {
    spans
        .iter()
        .filter(|span| span.parent == Some(parent))
        .map(|span| span.kind)
        .collect()
}

fn of(spans: &[Span], kind: Kind) -> Vec<&Span> {
    spans.iter().filter(|span| span.kind == kind).collect()
}

/// Checks what every run's spans share and returns its root: one run, its
/// spans numbered 1..=n without a gap (every span that started ended), in
/// start order, each inside its parent, the root's children one after
/// another and together no longer than the root.
fn check(spans: &[Span]) -> &Span {
    let root = &spans[0];
    assert_eq!((root.kind, root.seq, root.parent), (Kind::Run, 1, None));
    assert_ne!(root.run, 0);
    for (index, span) in spans.iter().enumerate() {
        assert_eq!(span.run, root.run, "{span:?}");
        assert_eq!(span.seq, index as u64 + 1, "{spans:#?}");
        assert!(span.start <= span.end, "{span:?}");
        if span.seq == 1 {
            continue;
        }
        let parent = &spans[span.parent.expect("only the root has no parent") as usize - 1];
        assert!(parent.seq < span.seq, "{span:?}");
        assert!(
            parent.start <= span.start && span.end <= parent.end,
            "{span:?} is outside {parent:?}"
        );
        // A request's sums are numbered when it ends; every other span is
        // numbered as it starts.
        if !SUMS.contains(&span.kind) {
            let previous = &spans[index - 1];
            assert!(previous.start <= span.start, "{previous:?} {span:?}");
        }
    }
    let children: Vec<&Span> = spans.iter().filter(|span| span.parent == Some(1)).collect();
    for pair in children.windows(2) {
        assert!(pair[0].end <= pair[1].start, "{pair:?}");
    }
    let covered: Duration = children.iter().map(|span| span.duration()).sum();
    assert!(
        covered <= root.duration(),
        "{covered:?} > {:?}",
        root.duration()
    );
    for span in spans.iter().filter(|span| SUMS.contains(&span.kind)) {
        let parent = &spans[span.parent.unwrap() as usize - 1];
        assert_eq!(parent.kind, Kind::Generate);
        assert_eq!(span.start, parent.start);
        assert!(span.items > 0, "{span:?}");
    }
    root
}

async fn execute(fixture: &Fixture) -> TurnOutcome {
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

#[tokio::test]
#[ignore = "spans_follow_each_run runs it in a process of its own"]
async fn recorded_spans() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let sink = Arc::new(Recorded::default());
    assert!(perf::install(sink.clone()));
    assert!(perf::installed());

    // A tool round with token counting: every kind of a turn, in order.
    let server = FakeServer::start(vec![
        counted(),
        tool_reply(
            "write-1",
            "write",
            json!({"path":"result.txt","content":"saved\n"}),
        ),
        counted(),
        answer("Saved."),
    ])
    .await;
    let endpoint = server
        .endpoint
        .clone()
        .with_tokenizer_endpoint(&format!("http://{}/tokenize", server.address))
        .unwrap();
    let fixture = Fixture::new(endpoint);
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    assert_eq!(server.finish().await.len(), 4);
    let spans = sink.take();
    let root = check(&spans);
    assert!(!root.incomplete);
    let request = [
        Kind::Admission,
        Kind::ContextCosts,
        Kind::PrepareRequest,
        Kind::CountTokens,
        Kind::Generate,
    ];
    let round = [
        &[Kind::LoadContext],
        request.as_slice(),
        // The assistant's call, then the tool after its context is read.
        &[
            Kind::Commit,
            Kind::LoadContext,
            Kind::ToolDispatch,
            Kind::ToolExecute,
            Kind::ToolSettle,
        ],
        // The request boundary after the tool's result.
        &[Kind::LoadContext, Kind::Commit],
        &request,
        // The answer and the final boundary.
        &[Kind::Commit, Kind::Commit],
    ]
    .concat();
    assert_eq!(kinds(&spans, 1), round, "{spans:#?}");
    for dispatch in of(&spans, Kind::ToolDispatch) {
        // PrepareTool and StartTool.
        assert_eq!(kinds(&spans, dispatch.seq), [Kind::Commit, Kind::Commit]);
    }
    for settle in of(&spans, Kind::ToolSettle) {
        assert!(kinds(&spans, settle.seq).contains(&Kind::Commit));
    }
    assert!(kinds(&spans, of(&spans, Kind::ToolExecute)[0].seq).is_empty());
    let generations = of(&spans, Kind::Generate);
    assert_eq!(generations.len(), 2);
    for (generate, bytes) in generations.iter().zip([
        "Checking.".len()
            + json!({"path":"result.txt","content":"saved\n"})
                .to_string()
                .len(),
        "Saved.".len(),
    ]) {
        assert!(!generate.incomplete);
        let opened = generate.opened.expect("the stream opened");
        let first = generate.first_event.expect("an event arrived");
        assert!(generate.start <= opened && opened <= first && first <= generate.end);
        assert_eq!(generate.bytes, bytes as u64, "{generate:?}");
        assert!(generate.items >= 2, "{generate:?}");
        assert_eq!(kinds(&spans, generate.seq), SUMS);
        let previews = spans
            .iter()
            .find(|span| span.kind == Kind::Preview && span.parent == Some(generate.seq))
            .unwrap();
        // An update per event and at least the final flush.
        assert!(previews.items > generate.items, "{previews:?}");
    }
    let loads = of(&spans, Kind::LoadContext);
    assert!(loads[2].items > loads[0].items, "{loads:?}");
    assert!(spans.iter().all(|span| !span.incomplete), "{spans:#?}");
    // Each count span holds the tokenizer's count, and each request span the
    // estimate the executor falls back on, which grows with the context.
    let counts: Vec<u64> = of(&spans, Kind::CountTokens)
        .iter()
        .map(|span| span.items)
        .collect();
    assert_eq!(counts, [3, 3]);
    let estimates: Vec<u64> = of(&spans, Kind::PrepareRequest)
        .iter()
        .map(|span| span.items)
        .collect();
    assert!(
        estimates.len() == 2 && 0 < estimates[0] && estimates[0] < estimates[1],
        "{estimates:?}"
    );

    // A Claude or Codex route's request takes the same spans. A Claude
    // endpoint counts the first request, which has no usage to anchor on,
    // after its estimate; Codex never counts. Block boundaries and a
    // thinking block's seal add events but no bytes.
    let local = FakeServer::start(Vec::new()).await;
    let claude = FakeAnthropic::start().await;
    claude.push(super::counted(1_234));
    claude.push(anthropic::thinking(CLAUDE, "Plan.", "sig-1", "Done."));
    let mut fixture = Fixture::new(local.endpoint.clone());
    fixture.executor.inference_router = Some(Arc::new(claude_router(
        &claude,
        CountTokensSupport::Supported,
    )));
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    assert_eq!(paths(&claude), [COUNT, MESSAGES]);
    let claude_spans = sink.take();
    let codex = FakeResponses::start().await;
    codex.push(responses::text(CODEX, "Done."));
    let mut fixture = Fixture::new(local.endpoint.clone());
    fixture.executor.inference_router = Some(Arc::new(codex_router(&codex)));
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    assert_eq!(codex.requests().len(), 1);
    let codex_spans = sink.take();
    assert!(local.finish().await.is_empty());
    let uncounted = [
        Kind::Admission,
        Kind::ContextCosts,
        Kind::PrepareRequest,
        Kind::Generate,
    ];
    for (spans, expected, bytes) in [
        (&claude_spans, request.as_slice(), "Plan.Done.".len()),
        (&codex_spans, uncounted.as_slice(), "Done.".len()),
    ] {
        let root = check(spans);
        assert!(spans.iter().all(|span| !span.incomplete), "{spans:#?}");
        assert_eq!(
            kinds(spans, root.seq),
            [
                &[Kind::LoadContext],
                expected,
                // The answer and the final boundary.
                &[Kind::Commit, Kind::Commit],
            ]
            .concat(),
            "{spans:#?}"
        );
        // The route's estimate of the request.
        assert!(of(spans, Kind::PrepareRequest)[0].items > 0, "{spans:#?}");
        let generate = of(spans, Kind::Generate)[0];
        assert!(generate.opened.is_some() && generate.first_event.is_some());
        assert_eq!(generate.bytes, bytes as u64, "{generate:?}");
        assert_eq!(kinds(spans, generate.seq), SUMS);
    }
    assert_eq!(of(&claude_spans, Kind::CountTokens)[0].items, 1_234);

    // A system prompt whose estimate leaves no room for a summary is
    // counted before the request is prepared, in a count span of its own.
    let server = FakeServer::start(vec![counted(), counted(), answer("Counted.")]).await;
    let endpoint = server
        .endpoint
        .clone()
        .with_tokenizer_endpoint(&format!("http://{}/tokenize", server.address))
        .unwrap();
    let mut fixture = Fixture::new(endpoint);
    fixture.executor.policy = CompactionPolicy::for_capacity(32_768, 1_024).unwrap();
    fixture.executor.custom_system_prompt = "Keep this project rule in mind. ".repeat(3_000).into();
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    assert_eq!(server.finish().await.len(), 3);
    let spans = sink.take();
    let root = check(&spans);
    assert!(!root.incomplete);
    assert_eq!(
        kinds(&spans, root.seq),
        [
            // The new system prompt is recorded, and the context read again.
            Kind::LoadContext,
            Kind::Commit,
            Kind::LoadContext,
            Kind::Admission,
            Kind::ContextCosts,
            Kind::CountTokens,
            Kind::PrepareRequest,
            Kind::CountTokens,
            Kind::Generate,
            Kind::Commit,
            Kind::Commit,
        ],
        "{spans:#?}"
    );
    assert!(
        of(&spans, Kind::CountTokens)
            .iter()
            .all(|span| span.items == 3 && !span.incomplete),
        "{spans:#?}"
    );

    // A transient failure waits out a retry backoff; the failed request's
    // span is incomplete.
    let server = FakeServer::start(vec![unavailable(), answer("Recovered.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    enable_retry(&mut fixture, Arc::new(TestClock::default()));
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    server.finish().await;
    let spans = sink.take();
    let root = check(&spans);
    assert!(root.run > 1);
    let waits = of(&spans, Kind::RetryWait);
    assert_eq!(waits.len(), 1, "{spans:#?}");
    assert!(!waits[0].incomplete);
    assert_eq!(waits[0].parent, Some(1));
    let generations = of(&spans, Kind::Generate);
    assert_eq!(
        generations
            .iter()
            .map(|span| (span.incomplete, span.first_event.is_some()))
            .collect::<Vec<_>>(),
        [(true, false), (false, true)]
    );
    assert!(generations[0].end <= waits[0].start && waits[0].end <= generations[1].start);

    // A capacity failure compacts: the summary request and its checkpoint
    // are inside the compaction span.
    let server = FakeServer::start(vec![
        capacity_error(),
        answer("The user asked for a file write, a read, and a report."),
        answer("The compacted conversation can continue."),
    ])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    server.finish().await;
    let spans = sink.take();
    check(&spans);
    let compactions = of(&spans, Kind::Compaction);
    assert_eq!(compactions.len(), 1, "{spans:#?}");
    assert!(!compactions[0].incomplete);
    assert_eq!(compactions[0].parent, Some(1));
    assert_eq!(kinds(&spans, compactions[0].seq), [Kind::Commit]);
    assert!(of(&spans, Kind::Generate)[0].incomplete);

    // Cancelling a streaming request ends its spans incomplete, and the
    // run's span ends when the run pauses.
    let streaming = || Reply {
        bytes: delta(json!({"content":"Still generating"}), Value::Null),
        hold_open: true,
        status: 200,
    };
    let server = FakeServer::start(vec![streaming()]).await;
    let fixture = Fixture::new(server.endpoint.clone());
    let cancellation = Cancellation::new();
    let cancel = async {
        server.http.wait_for_replies(1).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancellation.cancel();
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), cancellation.clone()),
            cancel
        )
    })
    .await
    .unwrap();
    assert!(matches!(outcome.unwrap(), TurnOutcome::Paused { .. }));
    server.finish().await;
    let spans = sink.take();
    let root = check(&spans);
    assert!(!root.incomplete);
    let generate = of(&spans, Kind::Generate)[0];
    assert!(generate.incomplete);
    assert!(generate.opened.is_some());
    assert!(of(&spans, Kind::StreamCpu)[0].incomplete);
    assert!(of(&spans, Kind::RequestSend)[0].incomplete);

    // Dropping the execution ends every open span incomplete, the run's
    // included.
    let server = FakeServer::start(vec![streaming()]).await;
    let fixture = Fixture::new(server.endpoint.clone());
    let execution = fixture
        .executor
        .execute(fixture.run.lease(), Cancellation::new());
    tokio::select! {
        _ = execution => panic!("the stream is held open"),
        () = async {
            server.http.wait_for_replies(1).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        } => {}
    }
    let spans = sink.take();
    let root = check(&spans);
    assert!(root.incomplete);
    assert!(of(&spans, Kind::Generate)[0].incomplete);
    assert!(
        spans
            .iter()
            .filter(|span| span.incomplete)
            .all(
                |span| matches!(span.kind, Kind::Run | Kind::Generate) || SUMS.contains(&span.kind)
            ),
        "{spans:#?}"
    );
    drop(server);

    // Work that returns an error ends its span incomplete, as a run that
    // fails ends its root.
    let failed = perf::run(Kind::Run, || async {
        perf::timed(Kind::Commit, || async { Ok::<_, &str>(()) }).await?;
        perf::timed(Kind::Commit, || async { Err::<(), _>("refused") }).await
    })
    .await;
    assert_eq!(failed, Err("refused"));
    let spans = sink.take();
    check(&spans);
    assert_eq!(
        spans
            .iter()
            .map(|span| (span.kind, span.parent, span.incomplete))
            .collect::<Vec<_>>(),
        [
            (Kind::Run, None, true),
            (Kind::Commit, Some(1), false),
            (Kind::Commit, Some(1), true)
        ]
    );

    // Outside a run a span has no run and no parent.
    let timer = perf::span(Kind::Commit);
    assert!(timer.is_recorded());
    timer.finish();
    let spans = sink.take();
    assert_eq!(
        spans
            .iter()
            .map(|span| (span.kind, span.run, span.seq, span.parent, span.incomplete))
            .collect::<Vec<_>>(),
        [(Kind::Commit, 0, 0, None, false)]
    );
    assert!(!perf::install(Arc::new(Recorded::default())));
}

#[test]
fn kinds_are_named_once() {
    let names: Vec<&str> = Kind::ALL.iter().map(|kind| kind.name()).collect();
    let mut unique = names.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), names.len());
    for kind in Kind::ALL {
        assert_eq!(Kind::named(kind.name()), Some(kind));
    }
    assert_eq!(Kind::named("frame"), None);
}
