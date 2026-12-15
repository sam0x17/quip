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
    let mut command = Command::new(env!("CARGO_BIN_EXE_quip-tools-exec-helper"));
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
        ((quip_tools::MAX_EXEC_GATE_BYTES + 1) as u32)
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

#[test]
fn a_guarded_frame_needs_an_explicit_grant_before_owner_eof() {
    let root = tempfile::tempdir().unwrap();
    let mut command = request("printf done > marker");
    command["version"] = 3.into();
    let bytes = frame(command);
    for tail in [&b""[..], &b"X"[..], &b"GG"[..]] {
        let mut frame = bytes.clone();
        frame.extend_from_slice(tail);
        assert!(!run(root.path(), &frame).status.success());
        assert!(!root.path().join("marker").exists());
    }
    let mut allowed = bytes;
    allowed.push(b'G');
    assert!(run(root.path(), &allowed).status.success());
    assert_eq!(fs::read(root.path().join("marker")).unwrap(), b"done");
}

#[test]
fn losing_the_owner_pipe_stops_the_reserved_group_and_its_descendants() {
    use std::{
        io::Read,
        os::unix::process::{CommandExt, ExitStatusExt},
        time::Instant,
    };
    let root = tempfile::tempdir().unwrap();
    let mut guard = Command::new(env!("CARGO_BIN_EXE_quip-tools-exec-helper"))
        .arg("__shell-guard")
        .env_clear()
        .current_dir(root.path())
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut group = [0; 4];
    guard.stdout.take().unwrap().read_exact(&mut group).unwrap();
    let group = i32::from_be_bytes(group);
    assert!(group > 0 && group != guard.id() as i32);
    let shell = Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"/bin/sh -c 'echo ready > armed; sleep 2; echo escaped > survivor' & wait"#)
        .env_clear()
        .current_dir(root.path())
        .process_group(group)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !root.path().join("armed").exists() {
        assert!(Instant::now() < deadline, "child never armed");
        std::thread::sleep(Duration::from_millis(5));
    }
    // This is the exact notification the guard receives after SIGKILL.
    drop(guard.stdin.take());
    // The grandchild also holds stdout. A surviving writer would finish its
    // delayed side effect before wait_with_output could observe EOF.
    assert_eq!(shell.wait_with_output().unwrap().status.signal(), Some(9));
    assert!(guard.wait().unwrap().success());
    assert!(!root.path().join("survivor").exists());
}

#[test]
fn a_complete_git_frame_cannot_start_on_owner_eof_without_its_grant() {
    let root = tempfile::tempdir().unwrap();
    let mut frame = frame(json!({
        "version":4,
        "program":b"/bin/sh",
        "arguments":[&b"-c"[..], &b"printf changed > marker"[..]]
    }));
    assert!(!run(root.path(), &frame).status.success());
    assert!(!root.path().join("marker").exists());
    frame.push(b'G');
    assert!(run(root.path(), &frame).status.success());
    assert_eq!(fs::read(root.path().join("marker")).unwrap(), b"changed");
}

#[test]
fn releasing_a_stopped_job_reaps_only_its_placeholder() {
    use rustix::process::{Pid, Signal, kill_process_group};
    use std::{io::Read, os::unix::process::CommandExt, time::Instant};

    let mut guard = Command::new(env!("CARGO_BIN_EXE_quip-tools-exec-helper"))
        .arg("__shell-guard")
        .env_clear()
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut bytes = [0; 4];
    guard.stdout.take().unwrap().read_exact(&mut bytes).unwrap();
    let group = i32::from_be_bytes(bytes);
    assert!(group > 1 && group != guard.id() as i32);
    let mut job = Command::new("/bin/cat")
        .process_group(group)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let group = Pid::from_raw(group).unwrap();
    kill_process_group(group, Signal::STOP).unwrap();
    guard.stdin.take().unwrap().write_all(b"J").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let released = loop {
        if let Some(status) = guard.try_wait().unwrap() {
            break status.success();
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // The unreaped job still reserves the group, including on failure.
    let _ = kill_process_group(group, Signal::CONT);
    job.stdin.take().unwrap().write_all(b"resumed").unwrap();
    let output = job.wait_with_output().unwrap();
    assert!(guard.wait().unwrap().success());
    assert_eq!(output.stdout, b"resumed");
    assert!(released, "shutdown waited for a stopped process group");
}
