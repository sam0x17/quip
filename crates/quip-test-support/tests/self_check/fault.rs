//! A fault plan stops a real process at a point, through the environment as
//! the `quip` binary reads it, so the test can kill it there.

use quip_test_support::{
    fault::{self, Action, Errno, FaultPlan, Role},
    process::ChildGuard,
};
use std::{
    env, fs,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

const OUTPUT: &str = "QUIP_TEST_FAULT_OUTPUT";
const POINT: &str = "tool.dispatch.after_start";

fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("quip-fault-")
        .tempdir_in("/tmp")
        .unwrap()
}

// Reads the plan as the CLI role, then passes the point three times, logging
// each pass, and reports an injected blob error.
quip_test_support::helper!(fault_plan_helper, {
    let output = PathBuf::from(env::var_os(OUTPUT).unwrap());
    if let Err(error) = quip_types::fault::init_from_env(Role::Cli) {
        fs::write(output.join("error"), error.to_string()).unwrap();
        return;
    }
    for pass in 1..=3 {
        quip_types::fault_point!("tool.dispatch.after_start", scope = &output);
        let mut log = fs::read_to_string(output.join("passes")).unwrap_or_default();
        log.push_str(&format!("{pass}\n"));
        fs::write(output.join("passes"), log).unwrap();
    }
    let blob = quip_types::fault::io("blob.write.data", None, Some(&output))
        .map(|error| error.to_string())
        .unwrap_or_default();
    fs::write(output.join("blob"), blob).unwrap();
});

struct Run {
    code: Option<i32>,
    signal: Option<i32>,
    passes: String,
    blob: Option<String>,
    error: Option<String>,
}

fn run_helper(output: &Path, plan: &FaultPlan) -> Run {
    let status = quip_test_support::reexec!(fault_plan_helper)
        .envs(plan.to_env())
        .env(OUTPUT, output)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    collect(output, status)
}

fn collect(output: &Path, status: std::process::ExitStatus) -> Run {
    let read = |name: &str| fs::read_to_string(output.join(name)).ok();
    Run {
        code: status.code(),
        signal: status.signal(),
        passes: read("passes").unwrap_or_default(),
        blob: read("blob"),
        error: read("error"),
    }
}

#[test]
fn a_paused_process_leaves_a_marker_and_dies_by_sigkill_at_the_point() {
    let root = scratch();
    let markers = root.path().join("markers");
    fs::create_dir(&markers).unwrap();
    let plan = FaultPlan::new()
        .markers(&markers)
        .cli(POINT, Action::Pause)
        .on_hit(2);
    let mut child = ChildGuard::spawn(
        quip_test_support::reexec!(fault_plan_helper)
            .envs(plan.to_env())
            .env(OUTPUT, root.path())
            .stdout(Stdio::null()),
    )
    .unwrap();
    let pid = fault::wait_reached_blocking(&markers, POINT, Duration::from_secs(10));
    assert_eq!(pid, child.id());
    // The marker stays, but the wait has reported its process.
    assert!(markers.join(format!("{POINT}.{pid}.reached")).is_file());
    assert_eq!(fault::reached(&markers, POINT), None);
    assert_eq!(fault::reached(&markers, "tool.settle.after_commit"), None);
    // Paused at the second pass: the first was logged, the second never is.
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        fs::read_to_string(root.path().join("passes")).unwrap(),
        "1\n"
    );
    quip_test_support::process::sigkill(pid);
    let status = child.wait_within(Duration::from_secs(10));
    let run = collect(root.path(), status);
    assert_eq!((run.code, run.signal), (None, Some(9)));
    assert_eq!(run.passes, "1\n");
    assert_eq!(run.blob, None);
}

#[tokio::test]
async fn the_asynchronous_wait_names_the_paused_process() {
    let root = scratch();
    let markers = root.path().join("markers");
    fs::create_dir(&markers).unwrap();
    let plan = FaultPlan::new().markers(&markers).cli(POINT, Action::Pause);
    let child = ChildGuard::spawn(
        quip_test_support::reexec!(fault_plan_helper)
            .envs(plan.to_env())
            .env(OUTPUT, root.path())
            .stdout(Stdio::null()),
    )
    .unwrap();
    let pid = fault::wait_reached(&markers, POINT, Duration::from_secs(10)).await;
    assert_eq!(pid, child.id());
    drop(child);
    assert!(!root.path().join("passes").exists());
}

#[test]
fn a_restarted_process_is_waited_for_not_the_one_it_replaced() {
    let root = scratch();
    let markers = root.path().join("markers");
    fs::create_dir(&markers).unwrap();
    let plan = FaultPlan::new().markers(&markers).cli(POINT, Action::Pause);
    let spawn = || {
        ChildGuard::spawn(
            quip_test_support::reexec!(fault_plan_helper)
                .envs(plan.to_env())
                .env(OUTPUT, root.path())
                .stdout(Stdio::null()),
        )
        .unwrap()
    };
    let mut first = spawn();
    let killed = fault::wait_reached_blocking(&markers, POINT, Duration::from_secs(10));
    assert_eq!(killed, first.id());
    quip_test_support::process::sigkill(killed);
    first.wait_within(Duration::from_secs(10));

    // The killed process's marker is still there, and is not returned again.
    assert!(markers.join(format!("{POINT}.{killed}.reached")).is_file());
    let second = spawn();
    let pid = fault::wait_reached_blocking(&markers, POINT, Duration::from_secs(10));
    assert_eq!(pid, second.id());
    assert_ne!(pid, killed);
}

#[test]
fn waits_report_each_marker_once_lowest_pid_first() {
    let root = scratch();
    let markers = root.path();
    let mark = |pid: u32| fs::write(markers.join(format!("{POINT}.{pid}.reached")), b"").unwrap();
    assert_eq!(fault::reached(&markers.join("missing"), POINT), None);
    mark(300);
    mark(200);
    fs::write(markers.join("tool.settle.after_commit.100.reached"), b"").unwrap();
    fs::write(markers.join(format!("{POINT}.100.reported")), b"").unwrap();
    // Reading reports nothing; waiting reports the lowest PID first.
    assert_eq!(fault::reached(markers, POINT), Some(200));
    assert_eq!(fault::reached(markers, POINT), Some(200));
    assert_eq!(
        fault::wait_reached_blocking(markers, POINT, Duration::from_secs(1)),
        200
    );
    assert_eq!(fault::reached(markers, POINT), Some(300));
    assert_eq!(
        fault::wait_reached_blocking(markers, POINT, Duration::from_secs(1)),
        300
    );
    // A thread of a reported process that marks the point again before the
    // process dies is not reported twice.
    fs::remove_file(markers.join(format!("{POINT}.200.reached"))).unwrap();
    mark(200);
    assert_eq!(fault::reached(markers, POINT), None);
    let waited = std::panic::catch_unwind(|| {
        fault::wait_reached_blocking(markers, POINT, Duration::from_millis(20))
    })
    .unwrap_err();
    let message = waited.downcast_ref::<String>().unwrap();
    assert!(
        message.starts_with(&format!(
            "no process reached fault point {POINT} within 20ms"
        )),
        "{message}"
    );
    // Another point's markers are its own.
    assert_eq!(
        fault::reached(markers, "tool.settle.after_commit"),
        Some(100)
    );
}

#[test]
fn exit_errors_roles_and_scopes_follow_the_plan() {
    // Exit at the third pass with the default code.
    let root = scratch();
    let plan = FaultPlan::new()
        .cli(POINT, Action::Exit(fault::DEFAULT_EXIT_CODE))
        .on_hit(3);
    let run = run_helper(root.path(), &plan);
    assert_eq!(run.code, Some(86));
    assert_eq!(run.passes, "1\n2\n");

    // An entry for the daemon role does nothing in a CLI process; an error
    // entry for the CLI fails the blob site.
    let root = scratch();
    let plan = FaultPlan::new()
        .daemon(POINT, Action::Exit(91))
        .cli("blob.write.data", Action::Error(Errno::Enospc));
    let run = run_helper(root.path(), &plan);
    assert_eq!(run.code, Some(0));
    assert_eq!(run.passes, "1\n2\n3\n");
    assert!(
        run.blob.unwrap().starts_with("No space left on device"),
        "the blob site was not failed"
    );

    // A scope elsewhere does not match the helper's sites; its own does.
    let root = scratch();
    let elsewhere = scratch();
    let plan = FaultPlan::new()
        .cli(POINT, Action::Exit(92))
        .scoped(elsewhere.path())
        .cli("blob.write.data", Action::Error(Errno::Eio))
        .scoped(root.path());
    let run = run_helper(root.path(), &plan);
    assert_eq!(run.code, Some(0));
    assert_eq!(run.passes, "1\n2\n3\n");
    assert!(run.blob.unwrap().starts_with("Input/output error"));
}

#[test]
fn a_misspelled_plan_is_refused_by_the_process_that_reads_it() {
    let root = scratch();
    let status = quip_test_support::reexec!(fault_plan_helper)
        .env(
            fault::FAULTS_VARIABLE,
            "daemon:tool.dispatch.after_strat=pause",
        )
        .env(OUTPUT, root.path())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    let run = collect(root.path(), status);
    assert_eq!(run.code, Some(0));
    assert_eq!(run.passes, "");
    assert!(
        run.error
            .unwrap()
            .starts_with("unknown fault point \"tool.dispatch.after_strat\"")
    );
}

#[test]
fn the_re_exported_plan_types_carry_the_feature_this_package_tests_with() {
    const { assert!(fault::ENABLED) };
    assert_eq!(fault::KNOWN_POINTS.len(), 15);
    assert_eq!(fault::MARKERS_VARIABLE, "QUIP_FAULT_MARKERS");
}
