//! The Codex pipe's version policy and calibration against
//! `quip-fake-codex-appserver` (CP §12.2-§12.4): an untested version
//! calibrates once against a private `app-server` (the fake in its stdio
//! mode, through a `codex` script) and runs with a notice, a failure blocks
//! it, and records are kept by version and binary.

#[path = "support/codex_fake.rs"]
mod codex_fake;

use codex_fake::*;
use quip_codex_pipe::CodexVersion;
use quip_models::{
    ErrorKind, ModelError,
    wire::codex_pipe::{
        CALIBRATION_FAILED, CalibrationRecord, CalibrationStore, CalibrationTarget, CodexBinary,
        CodexPipe, CodexPipeProvider, PipeNotice, PipeOptions, VERSION_BLOCKED, calibrate,
        find_binary,
    },
};
use serde_json::json;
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
    assert_eq!(answered(&provider).await, ["Hello", " from Codex."]);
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
    assert_eq!(answered(&provider).await, ["Hello", " from Codex."]);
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
        client_version,
    }
}

/// Calibration on its own: a faithful Codex passes with raw events on, and
/// one that rewrites what it is given fails on the echoes. `codex` is found on a `PATH` by version.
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
