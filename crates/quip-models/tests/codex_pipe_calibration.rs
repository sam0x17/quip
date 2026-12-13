//! The Codex pipe's version policy and calibration against
//! `quip-fake-codex-appserver` (CP §12.2-§12.4): an untested version
//! calibrates once against a private `app-server` (the fake in its stdio
//! mode, through a `codex` script) and runs with a notice, a failure blocks
//! it, records are kept by version and binary, and a Codex that refuses raw
//! events runs on the degrade path only when calibration allowed it.

#[path = "support/codex_fake.rs"]
mod codex_fake;

use codex_fake::*;
use quip_codex_pipe::CodexVersion;
use quip_models::{
    ErrorKind, FinishReason, ModelError, ModelEvent, ModelProvider, RequestMessage,
    wire::codex_pipe::{
        CALIBRATION_FAILED, CALIBRATION_UNFINISHED, CalibrationRecord, CalibrationStore,
        CalibrationTarget, CodexBinary, CodexPipe, CodexPipeProvider, PipeNotice, PipeOptions,
        VERSION_BLOCKED, calibrate, find_binary,
    },
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

const UNTESTED: &str = "0.176.0";

fn store(fake: &Fake) -> CalibrationStore {
    CalibrationStore::new(&fake.state())
}

/// The records kept so far.
fn records(fake: &Fake) -> Vec<CalibrationRecord> {
    let mut records: Vec<CalibrationRecord> = std::fs::read_dir(store(fake).directory())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .map(|entry| serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap())
        .collect();
    records.sort_by(|a, b| a.version.cmp(&b.version));
    records
}

/// How many times a `codex` script ran as an app-server.
fn app_servers(fake: &Fake) -> usize {
    fake.codex_runs()
        .iter()
        .filter(|run| run.as_str() == "app-server")
        .count()
}

fn pipe_with_codex(fake: &Fake, codex: &Path) -> Arc<CodexPipe> {
    fake.pipe_with(PipeOptions {
        codex_binary: Some(codex.to_owned()),
        ..PipeOptions::default()
    })
}

async fn refused(provider: &CodexPipeProvider) -> ModelError {
    match provider.stream(hello()).await {
        Ok(_) => panic!("the step ran"),
        Err(error) => error,
    }
}

async fn answered(provider: &CodexPipeProvider) -> Vec<String> {
    let mut stream = provider.stream(hello()).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    texts(&events).into_iter().map(str::to_owned).collect()
}

/// An untested version calibrates once against a private app-server in a
/// scratch `CODEX_HOME`, which starts its threads exactly as the pipe
/// does, then runs with a notice shown once; the passing record is kept by
/// version and binary, so another pipe over the same state doesn't
/// calibrate again.
#[tokio::test(flavor = "multi_thread")]
async fn an_untested_version_calibrates_once_and_runs_with_a_notice() {
    let mut fake = Fake::start_versioned("text", UNTESTED);
    let codex = fake.codex(UNTESTED, "text");
    let pipe = pipe_with_codex(&fake, &codex);
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), fake.settings(PROVIDER));
    let mut waits = Vec::new();
    let mut stream = provider
        .stream_with_version_wait(hello(), |state| waits.push(state))
        .await
        .unwrap();
    assert_eq!(waits, [true, false]);
    let (events, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert_eq!(texts(&events), ["Hello", " from Codex."]);
    drop(stream);
    assert_eq!(
        pipe.take_notices(),
        [PipeNotice::UntestedVersion {
            version: UNTESTED.into()
        }]
    );
    assert_eq!(fake.codex_runs(), ["--version", "app-server"]);
    let private = fake.codex_record();
    no_violations(&private);
    // Scenarios 1-3 on one thread, 5 and 6 on their own.
    assert_eq!(private["threads_started"], 3);
    assert_eq!(private["tool_answers"], json!([{"id": 0}, {"id": 1}]));
    assert_eq!(len(&private, "interrupts"), 1);
    let kept = records(&fake);
    assert_eq!(kept.len(), 1);
    assert!(kept[0].passed, "{:?}", kept[0].failures);
    assert!(kept[0].raw_events);
    assert_eq!(kept[0].version, UNTESTED);
    assert_eq!(kept[0].binary.len(), 16);
    // The scratch home is gone, and nothing was written to the daemon's.
    let scratch = store(&fake).directory().join("scratch");
    assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
    assert!(!fake.home().join("config.toml").exists());

    // The verdict holds for the pipe: no other run, no second notice.
    let mut stream = provider
        .stream_with_version_wait(hello(), |_| panic!("cached verdict waited"))
        .await
        .unwrap();
    let (events, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert_eq!(texts(&events), ["Hello", " from Codex."]);
    drop(stream);
    assert_eq!(pipe.take_notices(), []);
    assert_eq!(app_servers(&fake), 1);

    // Another pipe finds the record: it checks the binary's version only.
    let again = pipe_with_codex(&fake, &codex);
    let provider = CodexPipeProvider::new(Arc::clone(&again), fake.settings(PROVIDER));
    assert_eq!(answered(&provider).await, ["Hello", " from Codex."]);
    assert_eq!(fake.codex_runs(), ["--version", "app-server", "--version"]);
    assert_eq!(
        again.take_notices(),
        [PipeNotice::UntestedVersion {
            version: UNTESTED.into()
        }]
    );
    let record = fake.released(2).await;
    no_violations(&record);
}

/// A version that fails calibration is blocked with
/// `codex.pipe_calibration_failed`, naming what failed, before any thread
/// starts on the daemon; the failed record is kept, so nothing calibrates
/// again until Codex changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_calibration_blocks_the_version_and_is_not_rerun() {
    let mut fake = Fake::start_versioned("text", UNTESTED);
    let codex = fake.codex(UNTESTED, "notify_canary");
    let pipe = pipe_with_codex(&fake, &codex);
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), fake.settings(PROVIDER));
    let error = refused(&provider).await;
    assert_eq!(error.kind, ErrorKind::Refused);
    assert_eq!(error.provider_code.as_deref(), Some(CALIBRATION_FAILED));
    assert!(
        error.message.contains("notify program ran"),
        "{}",
        error.message
    );
    assert!(!error.is_transient());
    let kept = records(&fake);
    assert_eq!(kept.len(), 1);
    assert!(!kept[0].passed);
    assert_eq!(kept[0].failures, ["the canary notify program ran"]);

    let again = refused(&provider).await;
    assert_eq!(again.provider_code.as_deref(), Some(CALIBRATION_FAILED));
    let other = CodexPipeProvider::new(pipe_with_codex(&fake, &codex), fake.settings(PROVIDER));
    let third = refused(&other).await;
    assert_eq!(third.provider_code.as_deref(), Some(CALIBRATION_FAILED));
    assert_eq!(app_servers(&fake), 1);
    assert_eq!(pipe.take_notices(), []);

    let record = fake.record();
    no_violations(&record);
    assert_eq!(record["threads_started"], 0);
    assert_eq!(len(&record, "requests"), 0);
}

/// The configured developer instructions reaching a request fail
/// calibration even when everything else matches.
#[tokio::test(flavor = "multi_thread")]
async fn leaked_developer_instructions_fail_calibration() {
    let fake = Fake::start_versioned("text", UNTESTED);
    let codex = fake.codex(UNTESTED, "leak_developer_instructions");
    let provider = CodexPipeProvider::new(pipe_with_codex(&fake, &codex), fake.settings(PROVIDER));
    let error = refused(&provider).await;
    assert_eq!(error.provider_code.as_deref(), Some(CALIBRATION_FAILED));
    assert_eq!(
        records(&fake)[0].failures,
        ["the canary developer instructions reached a request"]
    );
}

/// A Codex older than the minimum is refused with `codex.pipe_version`
/// before anything else, without looking for a binary.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_older_than_the_minimum_is_refused() {
    let mut fake = Fake::start_versioned("text", "0.174.2");
    let codex = fake.codex("0.174.2", "text");
    let provider = CodexPipeProvider::new(pipe_with_codex(&fake, &codex), fake.settings(PROVIDER));
    let error = refused(&provider).await;
    assert_eq!(error.kind, ErrorKind::Refused);
    assert_eq!(error.provider_code.as_deref(), Some(VERSION_BLOCKED));
    assert!(error.message.contains("0.174.2"), "{}", error.message);
    assert!(error.message.contains("0.175.0"), "{}", error.message);
    assert_eq!(fake.codex_runs(), Vec::<String>::new());
    assert_eq!(fake.record()["threads_started"], 0);
}

/// A route that asks for them gets the pipe's notices as its stream's first
/// events, each once, and they no longer wait on the pipe.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_reports_the_pipes_notices_once_when_asked() {
    let mut fake = Fake::start_versioned("text", UNTESTED);
    let codex = fake.codex(UNTESTED, "text");
    let pipe = pipe_with_codex(&fake, &codex);
    let mut settings = fake.settings(PROVIDER);
    settings.report_notices = true;
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), settings);
    let notices = |events: &[ModelEvent]| -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::Notice(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    };
    let mut stream = provider.stream(hello()).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert!(matches!(events.first(), Some(ModelEvent::Notice(_))));
    assert_eq!(
        notices(&events),
        [PipeNotice::UntestedVersion {
            version: UNTESTED.into()
        }
        .to_string()]
    );
    assert_eq!(texts(&events), ["Hello", " from Codex."]);
    assert_eq!(pipe.take_notices(), []);
    drop(stream);
    let mut stream = provider.stream(hello()).await.unwrap();
    let (events, _) = drain(&mut stream).await;
    assert_eq!(notices(&events), Vec::<String>::new());
    drop(stream);
    let record = fake.released(2).await;
    no_violations(&record);
}

/// A summary's step reports none of the pipe's notices, which stay queued
/// for the next turn step that reports them.
#[tokio::test(flavor = "multi_thread")]
async fn a_summary_step_leaves_the_pipes_notices_for_the_next_turn_step() {
    let mut fake = Fake::start_versioned("text", UNTESTED);
    let codex = fake.codex(UNTESTED, "text");
    let pipe = pipe_with_codex(&fake, &codex);
    let mut settings = fake.settings(PROVIDER);
    settings.report_notices = true;
    let turn = ModelProvider::from(CodexPipeProvider::new(Arc::clone(&pipe), settings));
    let summary = turn.without_notices();
    let ModelProvider::CodexPipe(quiet) = &summary else {
        panic!("still the pipe");
    };
    assert!(!quiet.settings().report_notices);
    let response = summary.complete(hello()).await.unwrap();
    assert_eq!(response.text, "Hello from Codex.");
    let mut stream = turn.stream(hello()).await.unwrap();
    let mut reported = Vec::new();
    while let Some(event) = stream.next_event().await.unwrap() {
        if let ModelEvent::Notice(text) = event {
            reported.push(text);
        }
    }
    assert_eq!(
        reported,
        [PipeNotice::UntestedVersion {
            version: UNTESTED.into()
        }
        .to_string()]
    );
    assert_eq!(pipe.take_notices(), []);
    drop(stream);
    no_violations(&fake.released(2).await);
}

/// Without a `codex` of the daemon's version, an untested version runs on
/// the per-step audit alone, with the notice: a binary on the `PATH` of
/// another version isn't used.
#[tokio::test(flavor = "multi_thread")]
async fn an_untested_version_without_its_binary_runs_with_the_notice() {
    let mut fake = Fake::start_versioned("text", UNTESTED);
    let other = fake.codex("0.177.0", "text");
    let pipe = fake.pipe_with(PipeOptions {
        codex_path: Some(other.parent().unwrap().as_os_str().to_owned()),
        ..PipeOptions::default()
    });
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), fake.settings(PROVIDER));
    assert_eq!(answered(&provider).await, ["Hello", " from Codex."]);
    assert_eq!(
        pipe.take_notices(),
        [PipeNotice::UntestedVersion {
            version: UNTESTED.into()
        }]
    );
    assert_eq!(fake.codex_runs(), ["--version"]);
    assert_eq!(records(&fake), []);
    no_violations(&fake.released(1).await);
}

/// A route's `PATH` is where calibration looks for `codex`, before the
/// pipe's own: one pipe serves chats whose `PATH`s differ.
#[tokio::test(flavor = "multi_thread")]
async fn calibration_looks_for_codex_on_the_routes_path_first() {
    let mut fake = Fake::start_versioned("text", UNTESTED);
    let other = fake.codex("0.177.0", "text");
    let codex = fake.codex(UNTESTED, "text");
    let pipe = fake.pipe_with(PipeOptions {
        codex_path: Some(other.parent().unwrap().as_os_str().to_owned()),
        ..PipeOptions::default()
    });
    let mut settings = fake.settings(PROVIDER);
    settings.codex_path = Some(codex.parent().unwrap().as_os_str().to_owned());
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), settings);
    assert_eq!(answered(&provider).await, ["Hello", " from Codex."]);
    assert_eq!(fake.codex_runs(), ["--version", "app-server"]);
    let kept = records(&fake);
    assert_eq!(kept.len(), 1);
    assert!(kept[0].passed, "{:?}", kept[0].failures);
    no_violations(&fake.released(1).await);
}

fn look_up() -> Vec<RequestMessage> {
    vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("Look up two things."),
    ]
}

/// A Codex that refuses raw events calibrates without them; the record
/// says so, and the pipe then runs on the degrade path with its notice:
/// threads start without raw events, the stream is built from the deltas
/// and the tool-call requests, and the held calls' answers go on the same
/// turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_calibrated_version_without_raw_events_takes_the_degrade_path() {
    let mut fake = Fake::start_versioned("raw_events_refused", UNTESTED);
    let codex = fake.codex(UNTESTED, "raw_events_refused");
    let pipe = pipe_with_codex(&fake, &codex);
    let mut settings = fake.settings(PROVIDER);
    settings.session = Some("chat-1".into());
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), settings);
    let mut stream = provider
        .stream(request(look_up(), &["read", "write"]))
        .await
        .unwrap();
    let (events, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert!(stream.degraded());
    assert_eq!(texts(&events), ["Let me check."]);
    let held: Vec<&str> = stream
        .held_calls()
        .iter()
        .map(|call| call.call_id.as_str())
        .collect();
    assert_eq!(held, ["call_1_1", "call_1_2"]);
    let response = stream.result().unwrap().clone();
    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    let calls: Vec<(&str, &Value)> = response
        .tool_calls
        .iter()
        .map(|call| (call.name.as_str(), &call.arguments))
        .collect();
    assert_eq!(
        calls,
        [("read", &json!({"n": 1})), ("write", &json!({"n": 2}))]
    );
    assert_eq!(response.text, "Let me check.");
    drop(stream);
    assert_eq!(
        pipe.take_notices(),
        [
            PipeNotice::UntestedVersion {
                version: UNTESTED.into()
            },
            PipeNotice::Degraded {
                version: UNTESTED.into()
            },
        ]
    );
    let kept = records(&fake);
    assert!(kept[0].passed, "{:?}", kept[0].failures);
    assert!(!kept[0].raw_events);

    let mut answered = look_up();
    answered.push(RequestMessage::Assistant {
        parts: response.parts.clone(),
    });
    for (call_id, content) in [("call_1_1", "one"), ("call_1_2", "two")] {
        answered.push(RequestMessage::Tool {
            call_id: call_id.into(),
            content: content.into(),
            images: Vec::new(),
            image_frame: None,
        });
    }
    let mut second = provider
        .stream(request(answered, &["read", "write"]))
        .await
        .unwrap();
    let (events, error) = drain(&mut second).await;
    assert_eq!(error, None);
    assert_eq!(texts(&events), ["All done."]);
    assert_eq!(second.result().unwrap().text, "All done.");
    drop(second);

    let record = fake.record();
    no_violations(&record);
    assert_eq!(record["threads_started"], 1);
    let starts = frames(&record, "thread/start");
    assert_eq!(starts.len(), 1);
    assert!(starts[0]["params"].get("experimentalRawEvents").is_none());
    assert_eq!(record["tool_answers"], json!([{"id": 0}, {"id": 1}]));
}

/// A tested version that starts refusing raw events is drift: with no
/// `codex` to recalibrate, the pipe won't run on it.
#[tokio::test(flavor = "multi_thread")]
async fn refused_raw_events_without_calibration_block_the_version() {
    let mut fake = Fake::start("raw_events_refused");
    let provider = fake.provider(fake.settings(PROVIDER));
    let error = refused(&provider).await;
    assert_eq!(error.kind, ErrorKind::Refused);
    assert_eq!(error.provider_code.as_deref(), Some(VERSION_BLOCKED));
    let record = fake.record();
    assert_eq!(record["threads_started"], 0);
    assert_eq!(len(&record, "requests"), 0);
}

/// A tested version that starts refusing raw events recalibrates once with
/// its `codex`, and runs on the degrade path when that passes.
#[tokio::test(flavor = "multi_thread")]
async fn refused_raw_events_on_a_tested_version_recalibrate_once() {
    let mut fake = Fake::start("raw_events_refused");
    let codex = fake.codex("0.175.0", "raw_events_refused");
    let pipe = pipe_with_codex(&fake, &codex);
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert!(stream.degraded());
    drop(stream);
    assert_eq!(
        pipe.take_notices(),
        [PipeNotice::Degraded {
            version: "0.175.0".into()
        }]
    );
    assert_eq!(fake.codex_runs(), ["--version", "app-server"]);
    // The next step starts degraded at once.
    let mut stream = provider.stream(hello()).await.unwrap();
    drain(&mut stream).await;
    assert!(stream.degraded());
    drop(stream);
    assert_eq!(app_servers(&fake), 1);
    let record = fake.record();
    no_violations(&record);
    assert_eq!(record["threads_started"], 2);
}

async fn binary(fake: &Fake, version: &str, scenario: &str) -> CodexBinary {
    let codex = fake.codex(version, scenario);
    find_binary(
        Some(&codex),
        None,
        &CodexVersion::parse(version).unwrap(),
        &fake.state().join("scratch"),
    )
    .await
    .expect("the script reports its version")
}

fn target<'a>(catalog: &'a Path, client_version: &'a str) -> CalibrationTarget<'a> {
    CalibrationTarget {
        catalog,
        model: MODEL,
        lite: true,
        original_detail: false,
        client_version,
    }
}

/// Calibration on its own: a faithful Codex passes with raw events on, one
/// that refuses them passes with them off, one that asks for held calls
/// out of order passes, and one that rewrites what it is given fails on
/// the echoes. `codex` is found on a `PATH` by version.
#[tokio::test(flavor = "multi_thread")]
async fn calibration_checks_what_codex_does_with_what_the_pipe_sends() {
    let fake = Fake::start("text");
    let settings = fake.settings(PROVIDER);
    let catalog = settings.catalog.path().to_owned();
    let scratch = fake.state().join("scratch");

    let faithful = binary(&fake, UNTESTED, "text").await;
    let record = calibrate(&faithful, target(&catalog, VERSION), &scratch).await;
    assert!(record.passed, "{:?}", record.failures);
    assert!(record.raw_events);
    assert_eq!(record.version, UNTESTED);
    assert_eq!(record.binary, faithful.sha16);

    let refusing = binary(&fake, UNTESTED, "raw_events_refused").await;
    assert_ne!(refusing.sha16, faithful.sha16);
    let record = calibrate(&refusing, target(&catalog, VERSION), &scratch).await;
    assert!(record.passed, "{:?}", record.failures);
    assert!(!record.raw_events);

    // Codex may ask for held calls in any order; it records their outputs
    // in the calls' order.
    let reversed = binary(&fake, UNTESTED, "held_calls_reversed").await;
    let record = calibrate(&reversed, target(&catalog, VERSION), &scratch).await;
    assert!(record.passed, "{:?}", record.failures);

    let rewriting = binary(&fake, UNTESTED, "echo_changed").await;
    let record = calibrate(&rewriting, target(&catalog, VERSION), &scratch).await;
    assert!(!record.passed);
    assert_eq!(record.failures, ["the echoes differ"]);

    // On a PATH, the first `codex` of the version wins.
    let older = fake.codex("0.177.0", "text");
    let path =
        std::env::join_paths([older.parent().unwrap(), faithful.path.parent().unwrap()]).unwrap();
    let found = find_binary(
        None,
        Some(&path),
        &CodexVersion::parse(UNTESTED).unwrap(),
        &scratch,
    )
    .await
    .unwrap();
    assert_eq!(found, faithful);
}

/// A model off the Responses Lite shape keeps neither its tools nor its
/// system prompt in its history, as real Codex 0.175 does for gpt-5.5:
/// calibration expects no scaffold echoes and a first request that starts
/// with the system prompt and carries the tools in `tools`, with raw events
/// and without.
#[tokio::test(flavor = "multi_thread")]
async fn calibration_follows_a_model_that_keeps_its_tools_out_of_its_history() {
    let fake = Fake::start("text");
    let source = json!({"models": [{"slug": MODEL}]});
    let catalog =
        quip_models::wire::codex_pipe::PureCatalog::build(source.to_string().as_bytes(), &[MODEL])
            .unwrap()
            .write(&fake.state().join("catalog"))
            .unwrap();
    assert!(!catalog.lite(MODEL));
    let scratch = fake.state().join("scratch");
    let full = CalibrationTarget {
        lite: false,
        ..target(catalog.path(), VERSION)
    };
    for scenario in ["text", "raw_events_refused"] {
        let codex = binary(&fake, UNTESTED, scenario).await;
        let record = calibrate(&codex, full, &scratch).await;
        assert!(record.passed, "{scenario}: {:?}", record.failures);
        assert_eq!(record.raw_events, scenario == "text");
    }
    // Calibrated as if it were on the Lite shape, the same model fails.
    let codex = binary(&fake, UNTESTED, "text").await;
    let record = calibrate(&codex, target(catalog.path(), VERSION), &scratch).await;
    assert!(!record.passed);
}

/// A calibration that fails for its surroundings, here a private server
/// that dies at startup, keeps no record and refuses the step with
/// `codex.pipe_calibration_unfinished`, saying when it runs again; until
/// then no step calibrates, and the first step after calibrates again,
/// passes, and runs with the untested version's notice.
#[tokio::test(flavor = "multi_thread")]
async fn a_calibration_that_fails_for_its_surroundings_runs_again_later() {
    let mut fake = Fake::start_versioned("text", UNTESTED);
    let codex = fake.codex(UNTESTED, "dies_first");
    let wait = std::time::Duration::from_secs(1);
    let pipe = fake.pipe_with(PipeOptions {
        codex_binary: Some(codex.clone()),
        calibration_retry: wait,
        ..PipeOptions::default()
    });
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), fake.settings(PROVIDER));
    let error = refused(&provider).await;
    assert_eq!(error.kind, ErrorKind::Refused);
    assert_eq!(error.provider_code.as_deref(), Some(CALIBRATION_UNFINISHED));
    assert!(
        error.message.contains("codex app-server didn't initialize")
            && error.message.contains("tries again 1 s after"),
        "{}",
        error.message
    );
    assert!(!error.is_transient());
    assert!(records(&fake).is_empty());
    assert_eq!(app_servers(&fake), 1);

    // Within the wait, nothing calibrates.
    let again = refused(&provider).await;
    assert_eq!(again.provider_code.as_deref(), Some(CALIBRATION_UNFINISHED));
    assert_eq!(app_servers(&fake), 1);

    tokio::time::sleep(wait).await;
    assert_eq!(answered(&provider).await, ["Hello", " from Codex."]);
    assert_eq!(app_servers(&fake), 2);
    let kept = records(&fake);
    assert_eq!(kept.len(), 1);
    assert!(kept[0].passed && !kept[0].environmental);
    assert_eq!(kept[0].quip, VERSION);
    assert_eq!(
        pipe.take_notices(),
        [PipeNotice::UntestedVersion {
            version: UNTESTED.into()
        }]
    );
    let record = fake.released(1).await;
    no_violations(&record);
}

/// `recalibrate` forgets a failed version's records and verdict: the next
/// step calibrates it again.
#[tokio::test(flavor = "multi_thread")]
async fn recalibrate_makes_a_blocked_version_calibrate_again() {
    let fake = Fake::start_versioned("text", UNTESTED);
    let codex = fake.codex(UNTESTED, "notify_canary");
    let pipe = pipe_with_codex(&fake, &codex);
    let provider = CodexPipeProvider::new(Arc::clone(&pipe), fake.settings(PROVIDER));
    let error = refused(&provider).await;
    assert_eq!(error.provider_code.as_deref(), Some(CALIBRATION_FAILED));
    assert_eq!(records(&fake).len(), 1);
    refused(&provider).await;
    assert_eq!(app_servers(&fake), 1);

    pipe.recalibrate().await;
    assert!(records(&fake).is_empty());
    let error = refused(&provider).await;
    assert_eq!(error.provider_code.as_deref(), Some(CALIBRATION_FAILED));
    assert_eq!(app_servers(&fake), 2);
    assert_eq!(records(&fake).len(), 1);
}
