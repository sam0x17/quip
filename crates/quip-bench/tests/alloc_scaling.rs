//! B4 and B4a (performance design 4.8): what a client allocates to attach
//! to a chat and render it does not grow with the chat's history. `tail`
//! and `small` end with the same byte-identical tail, so a client of
//! `small` may hold at most 1 MiB more than one of `tail`, and may receive
//! no more of the history than one of `tail` does. Each scenario
//! runs in a `quip-perf __alloc-probe` process against a `quip-perf
//! __daemon` of its own, so only the client is counted.

use quip_bench::{
    Error,
    alloc::{self, Measurement, ProbeOptions, SCALING_ALLOWANCE, Scenario},
    daemon::{DaemonProcess, harness_command},
    fixtures::{Fixture, FixtureCache},
    guard::{Guard, HARNESS_MARKER},
    synth::Profile,
};
use quip_runtime::{Client, RuntimePaths};
use quip_test_support::dirs::RuntimeDirs;
use quip_types::{Branch, ClientAction, ServerResult, SessionId};
use std::path::Path;

/// The scenarios B4 and B4a gate in CI.
const GATED: [Scenario; 3] = [
    Scenario::Attach,
    Scenario::RenderAppend,
    Scenario::RenderResize,
];

fn quip_perf() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_quip-perf"))
}

/// A fixture cache under a temporary home that the guard protects.
struct Cache {
    _root: tempfile::TempDir,
    cache: FixtureCache,
}

fn cache() -> Cache {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().canonicalize().unwrap();
    let home = base.join("home");
    std::fs::create_dir(&home).unwrap();
    let guard = Guard::with_home(&home, []).unwrap();
    let cache = FixtureCache::open(base.join("fixtures"), guard).unwrap();
    Cache { _root: root, cache }
}

/// Runs `scenario` against a fresh daemon on a copy of `fixture`: every
/// probe starts from the fixture as built, so the append of one scenario
/// does not reach the next.
fn measure(fixture: &Fixture, scenario: Scenario) -> Measurement {
    let target = &fixture.manifest.target;
    if !scenario.needs_daemon() {
        let dirs = RuntimeDirs::new("alloc");
        fixture.copy_state(&dirs.state).unwrap();
        let paths = quip_runtime::RuntimePaths::new(&dirs.state, &dirs.config).unwrap();
        let options = ProbeOptions::new(paths, target.session_id, target.marker.clone());
        return alloc::run_probe(quip_perf(), scenario, &options).unwrap();
    }
    let daemon = DaemonProcess::start(quip_perf(), fixture).unwrap();
    let options = ProbeOptions::new(
        daemon.paths().clone(),
        target.session_id,
        target.marker.clone(),
    );
    let measurement = alloc::run_probe(quip_perf(), scenario, &options).unwrap();
    assert!(daemon.stop().unwrap().success());
    measurement
}

fn describe(profile: &str, measured: &Measurement) -> String {
    format!(
        "{:<14} {profile:<5} peak {:>10} total {:>11} retained {:>10} frames {:>4} \
         nodes {:>4} ({:>7} B) {:>8} µs",
        measured.scenario.name(),
        measured
            .peak
            .map_or_else(|| "masked".to_owned(), |peak| peak.to_string()),
        measured.total,
        measured.window.retained(),
        measured.frames,
        measured.nodes,
        measured.node_bytes,
        measured.elapsed_us,
    )
}

#[test]
fn a_longer_history_costs_the_client_at_most_a_mebibyte_more() {
    let cache = cache();
    let tail = cache.cache.fixture(Profile::Tail, 1).unwrap();
    let small = cache.cache.fixture(Profile::Small, 1).unwrap();
    assert!(small.manifest.target.nodes > tail.manifest.target.nodes);
    assert_eq!(small.manifest.target.marker, tail.manifest.target.marker);
    let mut failures = Vec::new();
    for scenario in GATED {
        let short = measure(&tail, scenario);
        let long = measure(&small, scenario);
        // Totals are informational (B4t): printed, never gated.
        println!("{}", describe("tail", &short));
        println!("{}", describe("small", &long));
        assert_eq!((short.scenario, long.scenario), (scenario, scenario));
        assert!(short.frames >= 1 && long.frames >= 1, "{short:?} {long:?}");
        // An attach and a commit each deliver one page of the shared tail.
        if scenario != Scenario::RenderResize {
            assert_eq!(short.nodes, 100, "{short:?}");
        }
        if let Err(failure) = alloc::check_scaling(&short, &long) {
            failures.push(failure);
        }
    }
    assert!(
        failures.is_empty(),
        "B4/B4a (peak L <= S + {SCALING_ALLOWANCE} bytes, history received L <= S): \
         {failures:#?}"
    );
}

#[test]
fn the_other_scenarios_raise_the_peak_they_measure() {
    let cache = cache();
    let tail = cache.cache.fixture(Profile::Tail, 1).unwrap();
    for scenario in Scenario::ALL
        .into_iter()
        .filter(|scenario| !GATED.contains(scenario))
    {
        let measured = measure(&tail, scenario);
        println!("{}", describe("tail", &measured));
        assert_eq!(measured.scenario, scenario);
        assert!(!measured.masked, "{measured:?}");
        assert!(measured.peak.is_some_and(|peak| peak > 0), "{measured:?}");
        assert!(measured.total > 0, "{measured:?}");
    }
}

/// The chat's active branch, as the daemon at `paths` has it.
fn active_branch(paths: &RuntimePaths, session_id: SessionId) -> Branch {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut client = Client::connect(paths).await.unwrap();
        let ServerResult::Session(session) = client
            .request(ClientAction::GetSession { session_id })
            .await
            .unwrap()
        else {
            panic!("no session");
        };
        let ServerResult::Branch(branch) = client
            .request(ClientAction::GetBranch {
                branch_id: session.active_branch,
            })
            .await
            .unwrap()
        else {
            panic!("no branch");
        };
        branch
    })
}

#[test]
fn a_probe_reaches_only_a_daemon_the_harness_started_on_its_own_copy() {
    let cache = cache();
    let tail = cache.cache.fixture(Profile::Tail, 1).unwrap();
    let target = &tail.manifest.target;
    let daemon = DaemonProcess::start(quip_perf(), &tail).unwrap();
    let paths = daemon.paths().clone();
    let before = active_branch(&paths, target.session_id);
    // Without the harness's marker, the binding beside it is not known to
    // be the harness's, so the daemon may serve someone's chat.
    std::fs::remove_file(paths.state.join(HARNESS_MARKER)).unwrap();
    let options = ProbeOptions::new(paths.clone(), target.session_id, target.marker.clone());
    match alloc::run_probe(quip_perf(), Scenario::RenderAppend, &options) {
        Err(Error::Refused(message)) => assert!(message.contains(HARNESS_MARKER), "{message}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    // The probe itself refuses as well when it is started directly.
    let output = harness_command(quip_perf())
        .arg("__alloc-probe")
        .arg("render_append")
        .arg("--state-dir")
        .arg(&paths.state)
        .arg("--config-dir")
        .arg(&paths.config)
        .arg("--session")
        .arg(target.session_id.to_string())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("refused"), "{stderr}");
    assert!(output.stdout.is_empty());
    // Nothing was committed.
    assert_eq!(active_branch(&paths, target.session_id), before);
    assert!(daemon.stop().unwrap().success());
}
