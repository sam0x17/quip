//! An SSH peer can advance a local check. It never chooses a revision,
//! an executable, a source or a command line for this installation.
use quip_types::{CommandId, PROTOCOL_VERSION};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

pub(super) const BUILD: &str = "QUIP_CONNECT_BUILD_1 ";
pub(crate) const PROTOCOL_FLAG: &str = "--connect-protocol-v1";

// Keep ordinary v1 transfers readable by earlier builds. SSH accepts
// arbitrary Unix path bytes, which JSON strings alone cannot preserve.
pub(super) mod identity {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::{
        ffi::OsString,
        os::unix::ffi::{OsStrExt, OsStringExt},
        path::PathBuf,
    };

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Identity {
        Text(String),
        Bytes(Vec<u8>),
    }

    pub fn serialize<S: Serializer>(
        path: &Option<PathBuf>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match path {
            Some(path) if path.to_str().is_none() => {
                path.as_os_str().as_bytes().serialize(serializer)
            }
            _ => path.serialize(serializer),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<PathBuf>, D::Error> {
        Ok(
            Option::<Identity>::deserialize(deserializer)?.map(|path| match path {
                Identity::Text(s) => s.into(),
                Identity::Bytes(bytes) => OsString::from_vec(bytes).into(),
            }),
        )
    }
}

fn revision(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn local_build() -> Option<&'static str> {
    quip_runtime::build_identity()
        .commit()
        .filter(|s| revision(s))
}

pub(super) fn build_hint(line: Option<&str>, id: CommandId) -> Option<String> {
    let (reply, build) = line?.strip_prefix(BUILD)?.split_once(' ')?;
    (reply == id.to_string() && revision(build)).then(|| build.to_owned())
}

/// The check also runs on a first connection to a different build. Git
/// hashes have no ordering. Let the usual local updater decide what is new.
#[derive(Default)]
pub(super) struct Changes {
    last: Option<String>,
    newer_protocol: bool,
    pending: bool,
    retry_at: Option<tokio::time::Instant>,
}

impl Changes {
    pub(super) fn observe(
        &mut self,
        build: Option<&str>,
        newer_protocol: bool,
        here: Option<&str>,
    ) -> bool {
        let changed = build.is_some() && build != self.last.as_deref();
        if changed {
            self.last = build.map(str::to_owned);
            self.pending = build != here;
            self.retry_at = None;
        }
        if newer_protocol && !self.newer_protocol {
            self.pending = true;
            self.retry_at = None;
        }
        self.newer_protocol = newer_protocol;
        self.pending
            && self
                .retry_at
                .is_none_or(|at| tokio::time::Instant::now() >= at)
    }

    pub(super) fn attempted(&mut self, retry: bool) {
        // Another terminal can briefly hold the source lock or have
        // just requested a check. Allow one retry after the shared cooldown.
        if retry && self.retry_at.is_none() {
            self.retry_at = Some(tokio::time::Instant::now() + Duration::from_secs(30));
        } else {
            self.pending = false;
        }
    }
}

// Only run the executable returned by the local service verifier. Stdin
// is closed. In particular, neither the draft nor a chat ID is available.
pub(super) async fn compatible(path: &Path) -> bool {
    let mut cmd = Command::new(path);
    cmd.args(["--version", PROTOCOL_FLAG])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let result = timeout(Duration::from_secs(3), async {
        let mut child = cmd.spawn().ok()?;
        let output = child.stdout.take()?;
        let (bytes, status) = tokio::try_join!(super::read_reply(output), child.wait()).ok()?;
        Some(status.success() && bytes == format!("{PROTOCOL_VERSION}\n").as_bytes())
    })
    .await;
    matches!(result, Ok(Some(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn different_builds_trigger_one_check_even_on_the_same_protocol() {
        let mut state = Changes::default();
        let here = Some("a");
        assert!(!state.observe(None, false, here));
        assert!(!state.observe(here, false, here));
        assert!(state.observe(Some("b"), false, here));
        // A build already in progress can defer the check.
        assert!(state.observe(Some("b"), false, here));
        state.attempted(false);
        assert!(!state.observe(Some("b"), false, here));
        assert!(!state.observe(None, false, here));
        assert!(!state.observe(Some("b"), false, here));
        assert!(state.observe(Some("c"), false, here));
        state.attempted(false);
        assert!(state.observe(None, true, here));
        state.attempted(false);
        assert!(!state.observe(None, true, here));
        assert!(!state.observe(here, false, here));
    }

    #[tokio::test(start_paused = true)]
    async fn an_update_during_cooldown_can_retry_once_without_polling_the_source() {
        let mut state = Changes::default();
        let observe = |s: &mut Changes| s.observe(Some("next"), false, Some("here"));
        assert!(observe(&mut state));
        state.attempted(true);
        tokio::time::advance(Duration::from_secs(29)).await;
        assert!(!observe(&mut state));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(observe(&mut state));
        state.attempted(true);
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(!observe(&mut state));
    }

    #[tokio::test]
    async fn only_a_matching_protocol_from_a_successful_local_check_allows_refresh() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        for (i, (response, expected)) in [
            (format!("echo {PROTOCOL_VERSION}"), true),
            (format!("echo {}", PROTOCOL_VERSION + 1), false),
            (format!("echo {PROTOCOL_VERSION}; exit 1"), false),
            (format!("echo banner; echo {PROTOCOL_VERSION}"), false),
            ("echo 'quip 0.1.0 (unknown)'".into(), false),
        ]
        .into_iter()
        .enumerate()
        {
            let path = temp.path().join(format!("candidate-{i}"));
            std::fs::write(&path, format!("#!/bin/sh\n[ \"$*\" = '--version --connect-protocol-v1' ] || exit 1\n{response}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(compatible(&path).await, expected, "{response}");
        }
        assert!(!compatible(&temp.path().join("missing")).await);
    }
}
