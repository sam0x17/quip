//! Ask the same host to check its own installation on an authenticated
//! SSH channel. The host chooses its update policy, source and launcher.
use super::{Endpoint, HANDSHAKE_BYTES, Options, read_reply};
use crate::update_cli::automatic::Watch;
use quip_runtime::{RuntimePaths, update_queue::SOURCE_CHECK_INTERVAL};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Child, time::timeout};

const RECORD: &str = "QUIP_UPDATE_CHECK_1 ";

/// This packet and the chat selector reject one another, including on
/// older hosts. No selection, prompt, or --new action is repeated.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Packet {
    pub(super) check_update_v1: PathBuf,
}

pub(super) fn serve(paths: &RuntimePaths, packet: Packet) -> super::Result<()> {
    if paths.socket() != packet.check_update_v1 {
        return Err("the remote installation changed".into());
    }
    check(paths);
    Ok(())
}

pub(super) fn check(paths: &RuntimePaths) {
    let wait = crate::update_cli::automatic::check(paths);
    println!("{RECORD}{}", wait.as_millis());
}

pub(super) fn watch(options: &Options, control: &Path, endpoint: &Endpoint) -> Option<Watch> {
    // Only a host advertising support receives further checks.
    let first = endpoint.check_after?;
    let packet = serde_json::to_vec(&Packet {
        check_update_v1: endpoint.socket.clone(),
    })
    .ok()
    .filter(|bytes| bytes.len() <= HANDSHAKE_BYTES)?;
    let mut command = options.bootstrap(control);
    // Opening the chat already triggered an immediate check.
    Some(Watch::start(first, move || {
        let child = command.spawn();
        let bytes = packet.clone();
        async move {
            timeout(Duration::from_secs(20), async {
                exchange(child.ok()?, &bytes).await
            })
            .await
            .ok()
            .flatten()
            .unwrap_or(SOURCE_CHECK_INTERVAL)
        }
    }))
}

async fn exchange(mut ssh: Child, packet: &[u8]) -> Option<Duration> {
    let mut input = ssh.stdin.take()?;
    let output = ssh.stdout.take()?;
    let errors = ssh.stderr.take()?;
    let send = async move {
        input.write_all(packet).await?;
        drop(input);
        Ok(())
    };
    let ((), out, _, status) =
        tokio::try_join!(send, read_reply(output), read_reply(errors), ssh.wait()).ok()?;
    if !status.success() {
        return None;
    }
    next_check(&out)
}

pub(super) fn next_check(response: &[u8]) -> Option<Duration> {
    delay(std::str::from_utf8(response).ok()?.lines().next_back()?)
}

pub(super) fn delay(line: &str) -> Option<Duration> {
    let remaining = line.strip_prefix(RECORD)?.parse::<u64>().ok()?;
    // The only host advice we accept is a bounded delay for the next
    // check of that host. A banner cannot request a command or busy loop.
    Some(Duration::from_millis(remaining).clamp(Duration::from_secs(10), SOURCE_CHECK_INTERVAL))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect_cli::Selection;

    #[test]
    fn a_remote_check_never_selects_a_chat_or_changes_installations() {
        let paths = RuntimePaths::new("/a", "/b").unwrap();
        let request = Packet {
            check_update_v1: paths.socket(),
        };
        let bytes = serde_json::to_vec(&request).unwrap();
        assert!(serde_json::from_slice::<Selection>(&bytes).is_err());
        assert!(
            serde_json::from_slice::<Packet>(br#"{"check_update_v1":"/a/daemon.sock","new":true}"#)
                .is_err()
        );
        let changed = RuntimePaths::new("/c", "/d").unwrap();
        assert!(serve(&changed, request).is_err());
    }

    #[tokio::test]
    async fn a_remote_timer_sends_one_check_without_replaying_the_open_action() {
        use std::process::Stdio;
        let temp = tempfile::tempdir().unwrap();
        let calls = temp.path().join("requests");
        let socket = temp.path().join("daemon.sock");
        let packet = serde_json::to_vec(&Packet {
            check_update_v1: socket.clone(),
        })
        .unwrap();
        let channel = |exit: &str| {
            tokio::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    r#"cat >> "$1"; echo >> "$1"; echo 'QUIP_UPDATE_CHECK_1 40000'; exit "$2""#,
                    "fixture",
                ])
                .arg(&calls)
                .arg(exit)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        };
        assert_eq!(
            exchange(channel("0"), &packet).await,
            Some(Duration::from_secs(40))
        );
        assert_eq!(exchange(channel("1"), &packet).await, None);
        let requests = std::fs::read_to_string(calls).unwrap();
        assert_eq!(requests.lines().count(), 2);
        for line in requests.lines() {
            assert_eq!(
                serde_json::from_str::<Packet>(line)
                    .unwrap()
                    .check_update_v1,
                socket
            );
            assert!(serde_json::from_str::<Selection>(line).is_err());
        }
    }

    #[test]
    fn remote_timing_cannot_spin_or_replace_the_local_schedule() {
        assert_eq!(
            next_check(b"banner\nQUIP_UPDATE_CHECK_1 42000\n"),
            Some(Duration::from_secs(42))
        );
        assert_eq!(
            next_check(b"QUIP_UPDATE_CHECK_1 0"),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            next_check(b"QUIP_UPDATE_CHECK_1 600000"),
            Some(Duration::from_secs(300))
        );
        assert_eq!(next_check(b"QUIP_UPDATE_CHECK_1 /path"), None);
        assert_eq!(next_check(b"QUIP_UPDATE_CHECK_1 2000\nextra"), None);
    }
}
