//! Process-group membership for user-only decisions. This is an
//! additional provenance check for local clients, not a sandbox.

use super::{process::process_group, spawning};
use quip_types::ProcessIdentity;
use rustix::process::Pid;
use std::{
    collections::BTreeMap,
    sync::{Mutex, PoisonError},
};

pub(super) const MARKER: &str = "QUIP_TOOL_PROCESS";

// Count overlapping owners so a late drop can never unregister another
// owner's group, even if a group number has been reused after reaping.
static GROUPS: Mutex<BTreeMap<u32, usize>> = Mutex::new(BTreeMap::new());

pub(super) struct ToolGroup(u32);

impl ToolGroup {
    /// Register before releasing the process-start lock.
    pub(super) fn register(group: u32) -> Self {
        let mut groups = GROUPS.lock().unwrap_or_else(PoisonError::into_inner);
        *groups.entry(group).or_default() += 1;
        Self(group)
    }
}

impl Drop for ToolGroup {
    fn drop(&mut self) {
        let mut groups = GROUPS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = groups.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                groups.remove(&self.0);
            }
        }
    }
}

/// Keep a reattached background job marked until the monitor retires it.
/// The caller supplies the identity from the job journal at recovery.
#[must_use]
pub fn track_tool_job(identity: &ProcessIdentity) -> impl Send + use<> {
    ToolGroup::register(identity.process_group.unwrap_or(identity.pid))
}

/// Whether a local socket peer belongs to a process group a model tool
/// started. An unidentified peer cannot make user-only decisions. Check at
/// accept and again before acting on a request that needs user authority.
pub fn is_tool_process(pid: Option<i32>) -> bool {
    let Some(pid) = pid.filter(|&value| value > 0).and_then(Pid::from_raw) else {
        return true;
    };
    // Newly spawned servers can connect before spawn() returns. Wait for
    // their registration even if the environment marker is missing.
    spawning::exclusive(|| {
        let Ok(group) = process_group(pid) else {
            return true;
        };
        let Ok(groups) = GROUPS.lock() else {
            return true;
        };
        groups.contains_key(&(group.as_raw_pid() as u32))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::shell::OwnedProcess;
    use std::{
        os::unix::process::CommandExt,
        process::{Command, Stdio},
        time::Duration,
    };
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[test]
    fn only_identifiable_non_tool_peers_can_approve() {
        for pid in [None, Some(-1), Some(0), Some(i32::MAX)] {
            assert!(is_tool_process(pid));
        }
        #[cfg(target_os = "linux")]
        let unidentified = nix::unistd::getpgrp().as_raw() == 0;
        #[cfg(target_os = "macos")]
        let unidentified = false;
        assert_eq!(
            is_tool_process(Some(std::process::id() as i32)),
            unidentified
        );
    }

    #[tokio::test]
    async fn process_group_covers_descendants_without_a_marker_and_expires() {
        // Both shells wait for us. The child starts with an empty environment.
        let started = spawning::exclusive(|| {
            Command::new("/bin/sh")
                .args([
                    "-c",
                    r#"/usr/bin/env -i /bin/sh -c 'echo $$; read value'; :"#,
                ])
                .env_clear()
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
        })
        .unwrap();
        let id = started.id();
        let mut process = OwnedProcess::new(started).unwrap();
        let (_stdin, stdout) = process.take_pipes().unwrap();
        let mut line = String::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            BufReader::new(stdout).read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let descendant = line.trim().parse::<i32>().unwrap();
        assert_ne!(descendant, id as i32);
        assert!(!is_tool_process(Some(descendant)));

        let job = ProcessIdentity {
            pid: descendant as u32,
            process_group: Some(id),
            boot_identity: "fixture".into(),
            start_identity: "fixture".into(),
        };
        let first = track_tool_job(&job);
        assert!(is_tool_process(Some(id as i32)));
        assert!(is_tool_process(Some(descendant)));
        let second = track_tool_job(&job);
        drop(first);
        assert!(is_tool_process(Some(descendant)));
        drop(second);
        assert!(!is_tool_process(Some(descendant)));
    }
}
