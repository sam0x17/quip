//! Privacy sentinels (EP §11.5), shared by the configuration and provider
//! tests.
//!
//! A sentinel is a unique synthetic credential, `QUIP-SENTINEL-<uuid>`.
//! Tests put one in every credential slot and then check that no output
//! holds the value or a recognizable fragment of it: the whole value, its
//! first eight characters (a truncated leak) and its last eight (a masked
//! display such as `…a1b2c3d4`).
#![allow(dead_code)]

use std::{
    collections::hash_map::RandomState,
    fmt,
    hash::{BuildHasher, Hasher},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

/// The fixed start of every sentinel.
pub const PREFIX: &str = "QUIP-SENTINEL-";

/// A unique synthetic credential.
#[derive(Clone, PartialEq, Eq)]
pub struct Sentinel(String);

impl Sentinel {
    /// A new sentinel with 128 random bits in UUID form.
    pub fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let mut bits = [0u64; 2];
        for part in &mut bits {
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
            *part = hasher.finish();
        }
        let hex = format!("{:016x}{:016x}", bits[0], bits[1]);
        Self(format!(
            "{PREFIX}{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        ))
    }

    /// A sentinel shaped like a claude.ai OAuth token (`sk-ant-oat…`), for
    /// the OAuth-shape guard.
    pub fn oauth_shaped() -> Self {
        Self(format!("sk-ant-oat01-{}", Self::new().0))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The fragments no output may contain.
    pub fn fragments(&self) -> [&str; 3] {
        let value = self.0.as_str();
        [value, &value[..8], &value[value.len() - 8..]]
    }

    /// The first fragment found in `haystack`, if any.
    pub fn find_in(&self, haystack: &[u8]) -> Option<&str> {
        self.fragments()
            .into_iter()
            .find(|fragment| contains(haystack, fragment.as_bytes()))
    }

    /// Panics, naming `what` but not the sentinel, when `haystack` holds a
    /// fragment.
    pub fn assert_absent(&self, what: &str, haystack: impl AsRef<[u8]>) {
        if let Some(fragment) = self.find_in(haystack.as_ref()) {
            panic!(
                "{what} holds a sentinel fragment of {} characters",
                fragment.len()
            );
        }
    }

    /// [`Self::assert_absent`] for every regular file under `dir`.
    pub fn assert_absent_in_dir(&self, dir: &Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                self.assert_absent_in_dir(&path);
            } else if kind.is_file() {
                self.assert_absent(&path.display().to_string(), std::fs::read(&path).unwrap());
            }
        }
    }
}

impl Default for Sentinel {
    fn default() -> Self {
        Self::new()
    }
}

// A failing assertion that prints a sentinel would itself leak it into test
// logs, which CI keeps; `Debug` shows only that this is a sentinel.
impl fmt::Debug for Sentinel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Sentinel(..)")
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}
