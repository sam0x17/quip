use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[test]
fn invalid_authentication_fails_before_startup_without_printing_the_value() {
    let directory = tempfile::tempdir().unwrap();
    let variable = "STRAPON_CLI_AUTH_VALIDATION_TEST";
    let secret = "private-test-token\ninvalid-header";
    for value in [None, Some(secret)] {
        let state = directory.path().join("state");
        let mut command = Command::new(env!("CARGO_BIN_EXE_strapon"));
        command
            .env_remove("HOME")
            .env_remove(variable)
            .arg("--state-dir")
            .arg(&state)
            .arg("--config-dir")
            .arg(directory.path().join("config"))
            .args([
                "daemon",
                "run",
                "--endpoint",
                "http://127.0.0.1:1/v1/chat/completions",
                "--auth-env",
                variable,
            ]);
        if let Some(value) = value {
            command.env(variable, value);
        }
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("invalid authentication unexpectedly kept the daemon alive");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let diagnostic = String::from_utf8(output.stderr).unwrap();
        assert!(
            diagnostic.contains("authentication") || diagnostic.contains("credential"),
            "{diagnostic}"
        );
        assert!(!diagnostic.contains("private-test-token"));
        assert!(!state.exists(), "invalid config must not start a daemon");
    }
}
