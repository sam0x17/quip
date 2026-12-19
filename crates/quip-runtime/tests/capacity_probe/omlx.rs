//! The oMLX oracle against the fake oMLX server.

use crate::{
    fake_omlx::{FakeOmlx, GIB, Script, TextDeltas},
    recall::{oracle, spec},
};
use quip_runtime::{
    capacity::probe::{
        Calibration, Markers, Oracle, OracleError, RECALL_OUTPUT_TOKENS, RecallPrompt, RecallSpec,
    },
    engine::omlx::OmlxOracle,
};

async fn prompt(oracle: &OmlxOracle, spec: &RecallSpec, target: u64) -> RecallPrompt {
    let calibration = Calibration::measure(oracle.provider(), spec).await.unwrap();
    RecallPrompt::build(
        oracle.provider(),
        spec,
        &calibration,
        Markers::random().unwrap(),
        target,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn full_window_sizes_the_actual_request_and_accepts_a_short_reply() {
    use quip_runtime::capacity::probe::{ProbeSession, RecallMode, RecallSession};
    use quip_types::{FULL_CONTEXT_MAX_INPUT, FULL_CONTEXT_MIN_INPUT};

    let server = FakeOmlx::start(Script::default()).await;
    let mut session = RecallSession::new(oracle(&server), spec(true));
    session.load().await.unwrap();
    let answer = session
        .ask(FULL_CONTEXT_MAX_INPUT, RecallMode::FullContext)
        .await
        .unwrap();
    assert!(answer.passed(), "{answer:?}");
    assert!((FULL_CONTEXT_MIN_INPUT..=FULL_CONTEXT_MAX_INPUT).contains(&answer.counted_tokens));
    assert_eq!(answer.output_tokens, Some(26));
    assert_eq!(
        server.with(|s| s.admitted.last().copied()),
        Some(answer.counted_tokens)
    );
}

#[tokio::test]
async fn full_window_refuses_a_smaller_backend_window_before_prefill() {
    use quip_runtime::capacity::probe::{ProbeSession, RecallMode, RecallSession};
    let server = FakeOmlx::start(Script {
        token_limit: 1_015_808,
        ..Default::default()
    })
    .await;
    let mut session = RecallSession::new(oracle(&server), spec(true));
    session.load().await.unwrap();
    let error = session
        .ask(quip_types::FULL_CONTEXT_MAX_INPUT, RecallMode::FullContext)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("below 1,048,576"));
    assert_eq!(server.with(|s| s.chats), 1);
}

#[tokio::test]
async fn a_passing_load_and_prompt_return_the_markers_and_numbers() {
    let server = FakeOmlx::start(Script::default()).await;
    let mut oracle = oracle(&server);
    let spec = spec(true);
    let warmup = prompt(&oracle, &spec, 8_192).await;
    let load = oracle.load(&warmup).await.unwrap();
    assert_eq!(load.model_bytes, 30 * GIB);
    assert_eq!(load.guard_ceiling_bytes, Some(96 * GIB));
    assert!(load.warmup.passed(), "{load:?}");
    assert!(load.load_time >= load.warmup.elapsed);

    let large = prompt(&oracle, &spec, 262_144).await;
    let answer = oracle.ask(&large).await.unwrap();
    assert!(answer.recalled && answer.complete, "{answer:?}");
    assert_eq!(answer.prompt_tokens, Some(large.counted_tokens()));
    assert!(answer.prompt_confirmed() && answer.passed());
    assert_eq!(answer.output_tokens, Some(u64::from(RECALL_OUTPUT_TOKENS)));
    let first_token = answer.first_token.unwrap();
    assert!(first_token <= answer.elapsed);
    assert!(
        answer
            .decode_tokens_per_second()
            .is_none_or(|rate| rate > 0.0)
    );
}

/// A guard ceiling `/health` reports in another shape is left out of the
/// load's record; the load and the health check still pass.
#[tokio::test]
async fn a_guard_ceiling_in_another_shape_is_not_recorded() {
    let server = FakeOmlx::start(Script {
        reported_ceiling: Some(serde_json::json!("96GB")),
        ..Script::default()
    })
    .await;
    let mut oracle = oracle(&server);
    let spec = spec(true);
    let warmup = prompt(&oracle, &spec, 8_192).await;
    let load = oracle.load(&warmup).await.unwrap();
    assert_eq!(load.guard_ceiling_bytes, None);
    assert_eq!(load.model_bytes, 30 * GIB);
    assert!(load.warmup.passed(), "{load:?}");
}

#[tokio::test]
async fn a_guard_refusal_is_parsed_into_its_fields() {
    let server = FakeOmlx::start(Script::default()).await;
    let mut oracle = oracle(&server);
    let spec = spec(true);
    let warmup = prompt(&oracle, &spec, 8_192).await;
    oracle.load(&warmup).await.unwrap();
    let large = prompt(&oracle, &spec, 300_000).await;
    // Lower the ceiling so the guard refuses the large prompt.
    let (ceiling, margin) = (36 * GIB, 3 * GIB);
    server.with(|script| script.ceiling_bytes = ceiling);

    let error = oracle.ask(&large).await.unwrap_err();
    let OracleError::Guard(rejection) = error else {
        panic!("a guard refusal, not {error:?}")
    };
    let tokens = large.counted_tokens();
    let kv = 22 * GIB / 1_000_000 * tokens;
    assert!(!rejection.aborted);
    assert_eq!(rejection.estimated_bytes, Some(30 * GIB + kv));
    assert_eq!(rejection.limit_bytes, Some(ceiling - margin));
    let near = |figure: Option<u64>, bytes: u64| figure.unwrap().abs_diff(bytes) <= GIB / 200;
    assert!(near(rejection.current_bytes, 30 * GIB), "{rejection:?}");
    assert!(near(rejection.kv_bytes, kv), "{rejection:?}");
    assert!(near(rejection.ceiling_bytes, ceiling), "{rejection:?}");
    assert!(near(rejection.margin_bytes, margin), "{rejection:?}");

    // A prompt below the limit still passes on the same engine.
    let answer = oracle.ask(&warmup).await.unwrap();
    assert!(answer.passed(), "{answer:?}");
}

#[tokio::test]
async fn recall_that_breaks_down_fails_the_prompt_but_not_the_request() {
    let server = FakeOmlx::start(Script {
        recall_limit: Some(100_000),
        ..Script::default()
    })
    .await;
    let mut oracle = oracle(&server);
    let spec = spec(false);
    let warmup = prompt(&oracle, &spec, 8_192).await;
    assert!(oracle.load(&warmup).await.unwrap().warmup.passed());
    let large = prompt(&oracle, &spec, 131_072).await;
    let answer = oracle.ask(&large).await.unwrap();
    assert!(answer.complete && answer.prompt_confirmed(), "{answer:?}");
    assert!(!answer.recalled && !answer.passed());
}

#[tokio::test]
async fn a_disconnect_mid_response_is_reported_and_the_engine_answers_again() {
    let server = FakeOmlx::start(Script::default()).await;
    let mut oracle = oracle(&server);
    let spec = spec(true);
    let warmup = prompt(&oracle, &spec, 8_192).await;
    oracle.load(&warmup).await.unwrap();

    server.with(|script| script.disconnect = true);
    let error = oracle.ask(&warmup).await.unwrap_err();
    assert_eq!(error, OracleError::Disconnected);
    assert_eq!(server.with(|script| script.chats), 2);

    let answer = oracle.ask(&warmup).await.unwrap();
    assert!(answer.passed(), "{answer:?}");
}

#[tokio::test]
async fn a_model_unloaded_by_the_end_of_a_response_is_an_eviction() {
    let server = FakeOmlx::start(Script::default()).await;
    let mut oracle = oracle(&server);
    let spec = spec(true);
    let warmup = prompt(&oracle, &spec, 8_192).await;
    oracle.load(&warmup).await.unwrap();
    server.with(|script| script.evict = true);
    assert_eq!(oracle.ask(&warmup).await.unwrap_err(), OracleError::Evicted);
}

#[tokio::test]
async fn an_engine_that_is_gone_is_a_disconnect() {
    let server = FakeOmlx::start(Script::default()).await;
    let mut oracle = oracle(&server);
    let spec = spec(false);
    let warmup = prompt(&oracle, &spec, 8_192).await;
    // Nothing listens on the oracle's port any more.
    let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = match gone.local_addr().unwrap() {
        std::net::SocketAddr::V4(address) => address,
        std::net::SocketAddr::V6(_) => unreachable!(),
    };
    drop(gone);
    let mut orphan = OmlxOracle::connect(
        address,
        crate::fake_omlx::KEY,
        crate::fake_omlx::ALIAS,
        std::process::id(),
    )
    .unwrap();
    assert_eq!(
        orphan.ask(&warmup).await.unwrap_err(),
        OracleError::Disconnected
    );
    assert!(oracle.ask(&warmup).await.unwrap().passed());
}

#[tokio::test]
async fn a_process_memory_unload_is_distinct_from_a_prompt_guard_refusal() {
    let server = FakeOmlx::start(Script::default()).await;
    let mut oracle = oracle(&server);
    let warmup = prompt(&oracle, &spec(true), 8_192).await;
    oracle.load(&warmup).await.unwrap();
    server.with(|script| script.pressure = true);
    let error = oracle.ask(&warmup).await.unwrap_err();
    assert!(matches!(error, OracleError::OutOfMemory(_)), "{error:?}");
}

#[tokio::test]
async fn ordinary_recall_accepts_both_combined_delta_shapes() {
    let server = FakeOmlx::start(Script::default()).await;
    let mut oracle = oracle(&server);
    let prompt = prompt(&oracle, &spec(false), 8_192).await;
    for shape in [TextDeltas::One, TextDeltas::Two] {
        server.with(|s| s.next_reply = Some((0..=u64::MAX, shape)));
        let answer = oracle.ask(&prompt).await.unwrap();
        assert!(answer.passed(), "{shape:?} {answer:?}");
        assert_eq!(answer.output_tokens, Some(26));
        assert!(answer.first_token.is_some());
    }
}
