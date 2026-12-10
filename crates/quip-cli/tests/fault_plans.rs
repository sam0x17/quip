//! How the `quip` binary treats fault plans. A workspace test build enables
//! `quip-types/fault-injection` and a lone `cargo test -p quip-cli` does not,
//! so CI checks both halves.

use std::{
    ffi::OsStr,
    fs,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::Path,
    process::{Command, Output, Stdio},
};

const QUIP: &str = env!("CARGO_BIN_EXE_quip");
const MISSPELLED: &str = "cli:tool.dispatch.after_strat=pause";

fn quip(root: &Path, arguments: &[&str], plan: Option<&str>) -> Output {
    quip_with(root, arguments, plan.map(OsStr::new))
}

fn quip_with(root: &Path, arguments: &[&str], plan: Option<&OsStr>) -> Output {
    let mut command = Command::new(QUIP);
    command
        .arg("--state-dir")
        .arg(root.join("state"))
        .arg("--config-dir")
        .arg(root.join("config"))
        .args(arguments)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null());
    if let Some(plan) = plan {
        command.env("QUIP_FAULTS", plan);
    }
    command.output().unwrap()
}

fn private_root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    root
}

#[test]
fn version_names_fault_injection_only_in_a_build_that_has_it() {
    let output = Command::new(QUIP)
        .arg("--version")
        .env_clear()
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let suffix = if quip_types::fault::ENABLED {
        " (fault-injection)"
    } else {
        ""
    };
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("quip {}{suffix}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn commands_check_the_plan_before_doing_anything() {
    let root = private_root();
    let valid = quip(
        root.path(),
        &["path"],
        Some("cli:tool.dispatch.after_start=pause;daemon:journal.max_page_count=param:8"),
    );
    assert!(valid.status.success(), "{valid:?}");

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
        // The process stopped before creating any state.
        assert!(!root.path().join("state").exists(), "{arguments:?}");
    }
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
