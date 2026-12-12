//! Stopping an orphan probe engine by its recorded identity, on Linux and
//! macOS (design section 8.4).

use super::{process_identity, stop_orphan};
use crate::capacity::ProbeEngine;
use std::{
    io::{BufRead, BufReader},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

/// A process group led by a shell whose child sleeps, as a probe router
/// and its worker are. The leader is reaped as soon as it exits. Returns
/// the leader's and the child's PIDs.
fn group() -> (u32, u32) {
    let mut leader = Command::new("/bin/sh")
        .args(["-c", "sleep 600 & echo $!; wait"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(leader.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let pid = leader.id();
    thread::spawn(move || leader.wait());
    (pid, line.trim().parse().unwrap())
}

/// A probe generation directory under `root`.
fn generation(root: &Path, parent: &str) -> PathBuf {
    let path = root.join("managed-omlx").join(parent).join("generation-1");
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("settings.json"), "{}").unwrap();
    path
}

fn recorded(pid: u32, generation: PathBuf) -> ProbeEngine {
    let (start_time, executable) = process_identity(pid).expect("a running process");
    ProbeEngine {
        pid,
        start_time,
        executable,
        generation,
    }
}

async fn gone(pid: u32) -> bool {
    for _ in 0..100 {
        if process_identity(pid).is_none() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

fn kill_group(pid: u32) {
    let pid = rustix::process::Pid::from_raw(pid as i32).unwrap();
    let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
}

#[tokio::test]
async fn an_orphan_probe_engine_and_its_group_are_stopped_by_identity() {
    let root = tempfile::tempdir().unwrap();
    let (leader, child) = group();
    let engine = recorded(leader, generation(root.path(), "probe-run 1"));
    assert!(process_identity(child).is_some());

    stop_orphan(&engine).await;
    assert!(gone(leader).await, "the recorded engine still runs");
    assert!(gone(child).await, "a process of its group still runs");
    assert!(!engine.generation.exists());
}

#[tokio::test]
async fn a_process_that_only_shares_the_pid_is_left_alone() {
    let root = tempfile::tempdir().unwrap();
    let (leader, child) = group();
    let mut engine = recorded(leader, generation(root.path(), "probe-run 2"));
    engine.start_time += 1;
    stop_orphan(&engine).await;
    let mut other = recorded(child, generation(root.path(), "probe-run 3"));
    other.executable = PathBuf::from("/not/the/recorded/engine");
    stop_orphan(&other).await;

    assert!(process_identity(leader).is_some());
    assert!(process_identity(child).is_some());
    // Its directory is the interrupted probe's all the same.
    assert!(!engine.generation.exists());
    assert!(!other.generation.exists());
    kill_group(leader);
}

#[tokio::test]
async fn only_a_directory_inside_a_probe_directory_is_removed() {
    let root = tempfile::tempdir().unwrap();
    let production = root.path().join("managed-omlx").join("generation-7");
    std::fs::create_dir_all(&production).unwrap();
    let engine = ProbeEngine {
        pid: u32::MAX,
        start_time: 0,
        executable: PathBuf::from("/bin/sh"),
        generation: production.clone(),
    };
    stop_orphan(&engine).await;
    assert!(production.exists());
}
