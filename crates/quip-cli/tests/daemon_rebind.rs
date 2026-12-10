use quip_runtime::{RuntimePaths, StateGuard};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

/// A state directory bound with `config` and then moved from `old-state` to
/// `new-state`, under a canonical temporary root with its own home.
struct Moved {
    _root: tempfile::TempDir,
    old: PathBuf,
    state: PathBuf,
    config: PathBuf,
    home: PathBuf,
}

impl Moved {
    fn new() -> Self {
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        let home = root.join("home");
        fs::create_dir(&home).unwrap();
        let paths = RuntimePaths::new(root.join("old-state"), root.join("config")).unwrap();
        let guard = StateGuard::acquire(&paths).unwrap();
        let (old, config) = (guard.paths.state.clone(), guard.paths.config.clone());
        drop(guard);
        let state = root.join("new-state");
        fs::rename(&old, &state).unwrap();
        Self {
            _root: directory,
            old,
            state,
            config,
            home,
        }
    }

    fn quip(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_quip"))
            .arg("--state-dir")
            .arg(&self.state)
            .arg("--config-dir")
            .arg(&self.config)
            .args(arguments)
            .env("HOME", &self.home)
            .env_remove("SHELL")
            .current_dir(&self.home)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn binding(&self) -> Vec<u8> {
        fs::read(self.state.join("binding.json")).unwrap()
    }

    fn rebind_command(&self) -> String {
        format!(
            "If you moved it, stop Quip and run: quip --state-dir {} --config-dir {} daemon \
             rebind --offline",
            self.state.display(),
            self.config.display()
        )
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// Where the user service of a binding with state directory `state` is
/// registered under `home`.
fn registration(home: &Path, state: &Path) -> PathBuf {
    use sha2::Digest;
    use std::os::unix::ffi::OsStrExt;
    let mut hasher = sha2::Sha256::new();
    hasher.update(rustix::process::geteuid().as_raw().to_be_bytes());
    hasher.update(state.as_os_str().as_bytes());
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let id = format!("io.quip.daemon.{}", &digest[..32]);
    if cfg!(target_os = "macos") {
        home.join("Library/LaunchAgents")
            .join(format!("{id}.plist"))
    } else {
        home.join(".config/systemd/user")
            .join(format!("{id}.service"))
    }
}

#[test]
fn rebind_needs_offline_and_a_confirmation_then_reports_the_change() {
    let moved = Moved::new();
    let before = moved.binding();

    let output = moved.quip(&["daemon", "rebind"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        stderr(&output),
        "quip: Rebind runs only while no daemon owns this state directory; stop it and pass \
         --offline.\n"
    );
    // Without a terminal there is no one to ask.
    let output = moved.quip(&["daemon", "rebind", "--offline"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        stderr(&output),
        "quip: rebind asks for confirmation; pass --yes to rebind without a terminal\n"
    );
    assert!(output.stdout.is_empty());
    assert_eq!(moved.binding(), before);

    let output = moved.quip(&["daemon", "rebind", "--offline", "--yes"]);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report,
        serde_json::json!({
            "rebound": true,
            "previous": {"state": moved.old, "config": moved.config},
            "state": moved.state,
            "config": moved.config,
            "state_changed": true,
            "rewritten_sessions": 0,
        })
    );
    let binding: Value = serde_json::from_slice(&moved.binding()).unwrap();
    assert_eq!(binding["state"], moved.state.to_str().unwrap());
    assert_eq!(
        binding["rebound_from"]["state"],
        moved.old.to_str().unwrap()
    );

    let output = moved.quip(&["daemon", "rebind", "--offline", "--yes"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        serde_json::json!({"rebound": false})
    );
}

#[test]
fn a_daemon_print_mode_and_the_doctor_name_the_rebind_command() {
    let moved = Moved::new();
    let first = format!(
        "state directory {} was bound as {} with config {} (this command uses {}).",
        moved.state.display(),
        moved.old.display(),
        moved.config.display(),
        moved.config.display()
    );
    let expected = format!("{first} {}", moved.rebind_command());

    let output = moved.quip(&["daemon", "run"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(stderr(&output), format!("quip: {expected}\n"));
    assert!(!moved.state.join("daemon.sock").exists());

    // A missing daemon exits 8, here with the rebind command.
    let output = moved.quip(&["-p", "hello"]);
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    assert_eq!(stderr(&output), format!("quip: {expected}\n"));

    let output = moved.quip(&["doctor", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let service = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "service")
        .unwrap();
    assert_eq!(service["status"], "failed");
    assert_eq!(service["detail"], format!("S{}", &expected[1..]));

    // Service commands stop at the binding before reaching the manager.
    let output = moved.quip(&["daemon", "status"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        stderr(&output),
        format!("quip: service ownership check failed: {expected}\n")
    );

    // After the rebind the same commands get past the binding.
    let output = moved.quip(&["daemon", "rebind", "--offline", "--yes"]);
    assert!(output.status.success(), "{output:?}");
    let output = moved.quip(&["-p", "hello"]);
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    assert!(
        stderr(&output).contains("quip daemon is unavailable"),
        "{output:?}"
    );
    assert!(!Path::new(&moved.old).exists());
}

#[test]
fn rebind_removes_only_a_service_it_can_verify_as_quips_own() {
    let moved = Moved::new();
    let before = moved.binding();
    let registration = registration(&moved.home, &moved.old);
    fs::create_dir_all(registration.parent().unwrap()).unwrap();
    fs::write(&registration, "fixture registration").unwrap();
    let previous = format!(
        "quip: the user service for the previous binding ({}, {})",
        moved.old.display(),
        moved.config.display()
    );

    let output = moved.quip(&["daemon", "rebind", "--offline", "--yes"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let text = stderr(&output);
    assert!(text.starts_with(&previous), "{text}");
    assert!(
        text.contains(". Rerun this command with --remove-stale-service, or remove it with these"),
        "{text}"
    );

    // A file Quip did not write is left for the printed commands, and no
    // service manager is asked anything.
    let output = moved.quip(&[
        "daemon",
        "rebind",
        "--offline",
        "--yes",
        "--remove-stale-service",
        "--rewrite-worktrees",
    ]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let text = stderr(&output);
    assert!(text.starts_with(&previous), "{text}");
    assert!(
        text.contains(
            "but --remove-stale-service removes only a registration Quip installed for that \
             binding, and it cannot be read: "
        ),
        "{text}"
    );
    assert!(registration.is_file());
    assert_eq!(moved.binding(), before);

    fs::remove_file(&registration).unwrap();
    let output = moved.quip(&[
        "daemon",
        "rebind",
        "--offline",
        "--yes",
        "--remove-stale-service",
        "--rewrite-worktrees",
    ]);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["rebound"], true);
    assert_eq!(report["rewritten_sessions"], 0);
    assert!(report.get("removed_service").is_none(), "{report}");
    assert!(report.get("next_steps").is_none(), "{report}");
}
