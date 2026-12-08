#![cfg(feature = "native")]

use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    process::{Command, Output, Stdio},
    time::Duration,
};

fn frame(value: Value) -> Vec<u8> {
    let payload = serde_json::to_vec(&value).unwrap();
    let mut frame = (payload.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(&payload);
    frame
}

fn request(command: &str) -> Value {
    json!({"version":1,"shell":b"/bin/sh","command":command})
}

fn helper(cwd: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_strapon-tools-exec-helper"));
    command
        .arg("__exec-gate")
        .current_dir(cwd)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn run(cwd: &std::path::Path, bytes: &[u8]) -> Output {
    let mut child = helper(cwd).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let _ = stdin.write_all(bytes);
    drop(stdin);
    child.wait_with_output().unwrap()
}

#[test]
fn rust_gate_executes_with_no_home_and_preserves_exit_status() {
    let root = tempfile::tempdir().unwrap();
    let output = run(
        root.path(),
        &frame(request(
            "test -z \"${HOME+x}\"; printf 'λ ready\\n'; exit 7",
        )),
    );
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout, "λ ready\n".as_bytes());
    assert!(output.stderr.is_empty());
}

#[test]
fn complete_request_is_not_authorized_until_stdin_closes() {
    let root = tempfile::tempdir().unwrap();
    let mut child = helper(root.path()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(&frame(request("printf done > marker")))
        .unwrap();
    std::thread::sleep(Duration::from_millis(30));
    assert!(child.try_wait().unwrap().is_none());
    assert!(!root.path().join("marker").exists());
    drop(stdin);
    assert!(child.wait_with_output().unwrap().status.success());
    assert_eq!(fs::read(root.path().join("marker")).unwrap(), b"done");
}

#[test]
fn malformed_truncated_oversized_or_extra_frames_never_run_user_code() {
    let root = tempfile::tempdir().unwrap();
    let valid = frame(request("printf bad > forbidden"));
    let mut extra = valid.clone();
    extra.push(b'\n');
    let mut wrong_version = request("printf bad > forbidden");
    wrong_version["version"] = 2.into();
    let mut unknown = request("printf bad > forbidden");
    unknown["unexpected"] = true.into();
    let mut nul_command = request("printf bad > forbidden");
    nul_command["command"] = "true\0printf bad > forbidden".into();
    let mut relative_shell = request("printf bad > forbidden");
    relative_shell["shell"] = json!(b"bin/sh");
    let invalid_json = b"\0\0\0\x03{??".to_vec();
    for bytes in [
        Vec::new(),
        vec![0],
        vec![0; 4],
        ((strapon_tools::MAX_EXEC_GATE_BYTES + 1) as u32)
            .to_be_bytes()
            .to_vec(),
        valid[..valid.len() - 1].to_vec(),
        extra,
        frame(wrong_version),
        frame(unknown),
        frame(nul_command),
        frame(relative_shell),
        invalid_json,
    ] {
        let output = run(root.path(), &bytes);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!root.path().join("forbidden").exists());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("printf bad"));
    }
}
