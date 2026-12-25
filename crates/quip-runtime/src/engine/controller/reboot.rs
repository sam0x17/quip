//! A failed restart must keep the router off while an old worker may be
//! alive. A different Linux boot proves the worker is gone. Keep the usual
//! inhibition intact for older daemons, missing evidence and deliberate stops.

use super::{Directory, INHIBITED, INTENT_FILE};
use crate::settings::filesystem::FileKey;
use quip_tools::process::current_boot;
use serde::{Deserialize, Serialize};

const MARKER: &str = "inference-restart-v1.json";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Restart {
    boot: String,
    // Directory::write replaces the inode even when a later stop writes
    // identical bytes. Bind the exception to this exact inhibition.
    intent: FileKey,
}

fn inhibition(directory: &Directory) -> Option<FileKey> {
    let (key, bytes) = directory
        .read_unless(INTENT_FILE, INHIBITED.len(), |_| false)
        .ok()??;
    (bytes.as_deref() == Some(INHIBITED)).then_some(key)
}

fn valid_boot(boot: &str) -> bool {
    boot.len() == 36
        && boot.bytes().enumerate().all(|(index, b)| match index {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit() && !b.is_ascii_uppercase(),
        })
}

pub(super) fn remember(directory: &Directory) {
    let Ok(boot) = current_boot() else { return };
    remember_on(directory, boot);
}

pub(super) fn remember_on(directory: &Directory, boot: String) {
    if !valid_boot(&boot) {
        return;
    }
    if let Some(intent) = inhibition(directory)
        && let Ok(bytes) = serde_json::to_vec(&Restart { boot, intent })
    {
        // Optional recovery must never obscure the shutdown diagnosis.
        let _ = directory.write(MARKER, &bytes, || Ok(()));
    }
}

/// Consume the recovery attempt before launch. Even if the driver is still
/// unavailable, the daemon should stay up and leave the engine stopped.
pub(super) fn take(directory: &Directory) -> bool {
    current_boot().is_ok_and(|boot| take_on(directory, &boot))
}

fn take_on(directory: &Directory, boot: &str) -> bool {
    let Ok(Some(bytes)) = directory.read(MARKER, 1024) else {
        return false;
    };
    let Ok(restart) = serde_json::from_slice::<Restart>(&bytes) else {
        return false;
    };
    valid_boot(boot)
        && valid_boot(&restart.boot)
        && boot != restart.boot
        && inhibition(directory) == Some(restart.intent)
        && directory.remove(MARKER, || Ok(())).is_ok()
}

pub(super) fn forget(directory: &Directory) {
    let _ = directory.remove(MARKER, || Ok(()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::controller::{EngineIntent, read_intent};
    const OTHER: &str = "cf4d5895-d810-4aed-8198-56e86a43f055";

    #[test]
    fn a_failed_restart_only_recovers_after_a_new_boot() {
        let temp = tempfile::tempdir().unwrap();
        let directory = Directory::create(&temp.path().join("state")).unwrap();
        let stop = || directory.write(INTENT_FILE, INHIBITED, || Ok(())).unwrap();
        let intent = || read_intent(&directory).unwrap();
        stop();
        assert!(!take_on(&directory, OTHER));
        assert_eq!(intent(), EngineIntent::Inhibited);
        remember(&directory);
        assert!(!take(&directory));
        assert!(!take_on(&directory, "invalid"));
        assert_eq!(intent(), EngineIntent::Inhibited);
        assert!(take_on(&directory, OTHER));
        assert!(!take_on(&directory, OTHER));
        assert_eq!(intent(), EngineIntent::Inhibited);
        assert!(directory.read(MARKER, 1024).unwrap().is_none());
        stop();
        remember(&directory);
        stop();
        assert!(!take_on(&directory, OTHER));
        assert_eq!(intent(), EngineIntent::Inhibited);
        directory.write(MARKER, b"{", || Ok(())).unwrap();
        assert!(!take_on(&directory, OTHER));
        assert_eq!(intent(), EngineIntent::Inhibited);
    }
}
