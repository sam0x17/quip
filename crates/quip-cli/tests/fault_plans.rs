//! How the `quip` binary treats fault plans. A workspace test build enables
//! `quip-types/fault-injection`, and CI runs these tests only in that build.
//! A lone `cargo test -p quip-cli --test fault_plans` builds `quip` without
//! the feature and runs the other half, which CI does not: there the shipped
//! binary's behavior rests on CI's dependency-tree check that no ordinary
//! build enables the feature, and on the `quip-types` tests without it, which
//! show that every point is then inert and nothing reads the plan.

use quip_test_support::{bounded, process::ChildGuard};
use std::{
    ffi::OsStr,
    fs,
    io::Read,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::Path,
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const QUIP: &str = env!("CARGO_BIN_EXE_quip");
const VALID: &str = "cli:tool.dispatch.after_start=pause;daemon:journal.max_page_count=param:8";
const MISSPELLED: &str = "cli:tool.dispatch.after_strat=pause";

/// `quip` with private state, config and home directories, a minimal
/// environment and, if given, a fault plan.
fn command(root: &Path, arguments: &[&str], plan: Option<&OsStr>) -> Command {
    let mut command = Command::new(QUIP);
    command
        .arg("--state-dir")
        .arg(root.join("state"))
        .arg("--config-dir")
        .arg(root.join("config"))
        .args(arguments)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.join("home"))
        .stdin(Stdio::null());
    if let Some(plan) = plan {
        command.env("QUIP_FAULTS", plan);
    }
    command
}

fn quip(root: &Path, arguments: &[&str], plan: Option<&str>) -> Output {
    quip_with(root, arguments, plan.map(OsStr::new))
}

fn quip_with(root: &Path, arguments: &[&str], plan: Option<&OsStr>) -> Output {
    run(&mut command(root, arguments, plan))
}

/// Runs `command` to the end, within the fixture bound: a command that should
/// have stopped at once, such as a `daemon run` that starts serving, is killed
/// with its process group and fails the test instead of hanging it.
fn run(command: &mut Command) -> Output {
    let mut child =
        ChildGuard::spawn(command.stdout(Stdio::piped()).stderr(Stdio::piped())).unwrap();
    let drain = |mut pipe: Box<dyn Read + Send>| {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes).unwrap();
            bytes
        })
    };
    let stdout = drain(Box::new(child.stdout().unwrap()));
    let stderr = drain(Box::new(child.stderr().unwrap()));
    let status = child.wait_within(bounded::DEFAULT);
    Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    }
}

/// A private root under `/tmp`, which keeps the daemon's socket path short.
fn private_root() -> tempfile::TempDir {
    let root = tempfile::Builder::new()
        .prefix("quip-fault-plans-")
        .tempdir_in("/tmp")
        .unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    root
}

/// The suffix follows the build's version and commit, which the doctor
/// test checks on their own.
#[test]
fn version_names_fault_injection_only_in_a_build_that_has_it() {
    let output = run(Command::new(QUIP).arg("--version").env_clear());
    assert!(output.status.success(), "{output:?}");
    let suffix = if quip_types::fault::ENABLED {
        " (fault-injection)"
    } else {
        ""
    };
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{}{suffix}\n", quip_runtime::build_identity())
    );
}

#[test]
fn commands_check_the_plan_before_doing_anything() {
    let root = private_root();
    let valid = quip(root.path(), &["path"], Some(VALID));
    assert!(valid.status.success(), "{valid:?}");
    assert!(!valid.stdout.is_empty(), "{valid:?}");

    if !quip_types::fault::ENABLED {
        // Without the feature the plan is never read.
        let output = quip(root.path(), &["path"], Some(MISSPELLED));
        assert!(output.status.success(), "{output:?}");
        return;
    }
    // The daemon reads only daemon entries and every other command only CLI
    // entries, but every entry is checked: a typo never passes.
    for arguments in [&["path"][..], &["daemon", "run"][..]] {
        let root = private_root();
        let output = quip(root.path(), arguments, Some(MISSPELLED));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {output:?}");
        assert!(
            stderr.starts_with(
                "quip: QUIP_FAULTS: unknown fault point \"tool.dispatch.after_strat\""
            ),
            "{arguments:?}: {stderr}"
        );
        // The process stopped before doing its work: `path` prints nothing,
        // and `daemon run` creates no state directory.
        assert!(output.stdout.is_empty(), "{arguments:?}: {output:?}");
        assert!(!root.path().join("state").exists(), "{arguments:?}");
    }

    // With a valid plan `daemon run` does create its state directory, so the
    // check above can fail.
    let root = private_root();
    let mut daemon = ChildGuard::spawn(
        command(root.path(), &["daemon", "run"], Some(OsStr::new(VALID)))
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .unwrap();
    let deadline = Instant::now() + bounded::DEFAULT;
    while !root.path().join("state").is_dir() {
        if let Some(status) = daemon.try_wait().unwrap() {
            panic!("daemon run exited with {status} before creating its state directory");
        }
        assert!(
            Instant::now() < deadline,
            "daemon run created no state directory within {:?}",
            bounded::DEFAULT
        );
        thread::sleep(Duration::from_millis(10));
    }
    daemon.kill();
}

#[test]
fn a_plan_that_is_not_utf_8_is_named_once() {
    if !quip_types::fault::ENABLED {
        return;
    }
    let root = private_root();
    let output = quip_with(
        root.path(),
        &["path"],
        Some(OsStr::from_bytes(b"cli:tool.dispatch.after_start=\xff")),
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "quip: QUIP_FAULTS: the plan is not valid UTF-8\n"
    );
    assert!(output.stdout.is_empty(), "{output:?}");
}

#[test]
fn hidden_process_helpers_never_read_a_plan() {
    let root = private_root();
    // With no request on its standard input the gate fails on its own terms,
    // before and without any check of the misspelled plan.
    let output = quip(root.path(), &["__exec-gate"], Some(MISSPELLED));
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("quip: "), "{stderr}");
    assert!(!stderr.contains("QUIP_FAULTS"), "{stderr}");
    assert!(!stderr.contains("fault point"), "{stderr}");
}
