use quip_runtime::{RuntimePaths, StateGuard};
use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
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
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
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
