#![cfg(feature = "native")]

use quip_tools::process::{Liveness, current_boot, identity, kill_group, liveness};
use std::{
    os::unix::process::CommandExt,
    process::{Command, Stdio},
};

#[test]
fn liveness_detects_exit_and_pid_reuse() {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "exec sleep 30"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let recorded = identity(child.id()).unwrap().expect("a live child");
    assert_eq!(recorded.pid, child.id());
    assert_eq!(recorded.process_group, Some(child.id()));
    assert_eq!(recorded.boot_identity, current_boot().unwrap());
    assert_eq!(liveness(&recorded), Liveness::Running);

    // Another process under the same PID has another start identity.
    let mut reused = recorded.clone();
    reused.start_identity.push_str("-earlier");
    assert_eq!(liveness(&reused), Liveness::Reused);
    // A process recorded before a reboot is gone whatever holds its PID now.
    let mut rebooted = recorded.clone();
    rebooted.boot_identity = "an-earlier-boot".into();
    assert_eq!(liveness(&rebooted), Liveness::Rebooted);
    // Neither impostor is signaled.
    assert!(!kill_group(&reused).unwrap());
    assert!(!kill_group(&rebooted).unwrap());
    assert_eq!(liveness(&recorded), Liveness::Running);

    // The recorded process is signaled through its group; until it is
    // reaped it is an exited zombie, then nothing.
    assert!(kill_group(&recorded).unwrap());
    let pid = rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
    rustix::process::waitid(
        rustix::process::WaitId::Pid(pid),
        rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOWAIT,
    )
    .unwrap();
    assert_eq!(liveness(&recorded), Liveness::Exited);
    assert_eq!(identity(child.id()).unwrap(), None);
    child.wait().unwrap();
    assert_eq!(liveness(&recorded), Liveness::Exited);
    assert_eq!(identity(child.id()).unwrap(), None);
    assert!(!kill_group(&recorded).unwrap());
}
