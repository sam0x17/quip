//! Which one-time provider notices were shown (CP §3.4, CT §3.3).
//!
//! The store holds only that a notice was shown: a SHA-256 digest of its
//! scope, the realpath its login lives under, the credential kind and the
//! notice's version, never a label or anything the notice said. It is one
//! owner-only file under Quip's state, written by a temporary file and a
//! rename, read leniently (a missing or damaged file reads as empty, so the
//! notice shows again) and bounded. A new notice version shows again.
//!
//! A notice counts as shown once a client has it, not when a route carries
//! it: [`NoticeStore::shown`] asks, and [`NoticeStore::record`] keeps the
//! answer when a client fetches a preview that holds the notice.

use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The store's file name under Quip's state directory.
pub(crate) const NOTICES_FILE: &str = "provider-notices.json";

/// The most notices kept; past it the oldest digests (in digest order)
/// go, so at worst a notice shows once more.
const MAX_SHOWN: usize = 256;

/// The largest file read; anything larger reads as empty.
const MAX_FILE_BYTES: u64 = 64 * 1024;

/// One notice for one login.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NoticeKey<'a> {
    /// The notice's family, such as `codex-pipe`.
    pub(crate) scope: &'static str,
    /// The realpath the login lives under, such as `CODEX_HOME`'s.
    pub(crate) home: &'a Path,
    /// The credential kind, such as `chatgpt`.
    pub(crate) kind: &'static str,
    pub(crate) version: u32,
}

impl NoticeKey<'_> {
    fn digest(&self) -> String {
        let home = std::fs::canonicalize(self.home).unwrap_or_else(|_| self.home.to_owned());
        let mut hasher = Sha256::new();
        for part in [
            self.scope.as_bytes(),
            home.as_os_str().as_encoded_bytes(),
            self.kind.as_bytes(),
            &self.version.to_be_bytes(),
        ] {
            hasher.update((part.len() as u64).to_be_bytes());
            hasher.update(part);
        }
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// A [`NoticeKey`] a route carries until a client has its notice.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OfferedKey {
    scope: &'static str,
    home: PathBuf,
    kind: &'static str,
    version: u32,
}

impl OfferedKey {
    fn of(key: &NoticeKey<'_>) -> Self {
        Self {
            scope: key.scope,
            home: key.home.to_owned(),
            kind: key.kind,
            version: key.version,
        }
    }

    fn key(&self) -> NoticeKey<'_> {
        NoticeKey {
            scope: self.scope,
            home: &self.home,
            kind: self.kind,
            version: self.version,
        }
    }
}

/// The most notice texts offered and not yet delivered; past it the
/// offers start over, so at worst a notice is carried once more.
const MAX_OFFERED: usize = 32;

/// The daemon's one-time provider notices: the shown-state in the store,
/// and the notices routes carry that no client has fetched yet, by text,
/// with the keys each stands for. A notice counts as shown only once a
/// client is handed a preview that holds it; until then every route for
/// its key carries it again (CP §3.4, CT §3.3). Shared by the Codex pipe
/// and the Claude-session transport.
#[derive(Debug, Default)]
pub(crate) struct Offers {
    /// `None` without Quip state: every notice is due every time, which
    /// only a test daemon sees.
    store: Option<NoticeStore>,
    offered: Mutex<HashMap<String, Vec<OfferedKey>>>,
}

impl Offers {
    pub(crate) fn new(state: &Path) -> Self {
        Self {
            store: Some(NoticeStore::new(state)),
            offered: Mutex::default(),
        }
    }

    /// Whether a route carries `key`'s notice: no client has had it yet.
    pub(crate) fn due(&self, key: &NoticeKey<'_>) -> bool {
        self.store.as_ref().is_none_or(|store| !store.shown(key))
    }

    /// Notes that a route carries `text`, the notice for `key`, so that a
    /// client fetching it records it as shown.
    pub(crate) fn offer(&self, text: &str, key: &NoticeKey<'_>) {
        if self.store.is_none() {
            return;
        }
        let mut offered = self
            .offered
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if offered.len() >= MAX_OFFERED && !offered.contains_key(text) {
            offered.clear();
        }
        let keys = offered.entry(text.to_owned()).or_default();
        let key = OfferedKey::of(key);
        if !keys.contains(&key) {
            keys.push(key);
        }
    }

    /// Records as shown each offered notice among `notices`, which a client
    /// was just handed.
    pub(crate) fn delivered(&self, notices: &[String]) {
        let Some(store) = &self.store else {
            return;
        };
        let keys: Vec<OfferedKey> = {
            let mut offered = self
                .offered
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if offered.is_empty() {
                return;
            }
            notices
                .iter()
                .filter_map(|notice| offered.remove(notice))
                .flatten()
                .collect()
        };
        for key in keys {
            store.record(&key.key());
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct ShownFile {
    version: u32,
    shown: BTreeSet<String>,
}

/// The shown-state of one-time notices.
#[derive(Debug)]
pub(crate) struct NoticeStore {
    path: PathBuf,
    /// Shown in this process, so a store that can't be written still shows
    /// each notice once per daemon.
    seen: Mutex<BTreeSet<String>>,
}

impl NoticeStore {
    pub(crate) fn new(state: &Path) -> Self {
        Self {
            path: state.join(NOTICES_FILE),
            seen: Mutex::default(),
        }
    }

    /// Whether `key`'s notice was shown: in this process, or by any
    /// process over the same state.
    pub(crate) fn shown(&self, key: &NoticeKey<'_>) -> bool {
        let digest = key.digest();
        let mut seen = self
            .seen
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if seen.contains(&digest) {
            return true;
        }
        if self.read().shown.contains(&digest) {
            seen.insert(digest);
            return true;
        }
        false
    }

    /// Records that `key`'s notice was shown: a client has it.
    pub(crate) fn record(&self, key: &NoticeKey<'_>) {
        let digest = key.digest();
        let mut seen = self
            .seen
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut file = self.read();
        if !file.shown.contains(&digest) {
            file.shown.insert(digest.clone());
            while file.shown.len() > MAX_SHOWN {
                let oldest = file.shown.iter().next().cloned();
                if let Some(oldest) = oldest.filter(|oldest| *oldest != digest) {
                    file.shown.remove(&oldest);
                } else {
                    break;
                }
            }
            file.version = 1;
            // A store that can't be written shows the notice again next
            // time; this process remembers it.
            let _ = self.write(&file);
        }
        seen.insert(digest);
    }

    fn read(&self) -> ShownFile {
        let Ok(metadata) = std::fs::symlink_metadata(&self.path) else {
            return ShownFile::default();
        };
        if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
            return ShownFile::default();
        }
        std::fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ShownFile>(&bytes).ok())
            .map(|mut file| {
                file.shown.retain(|digest| {
                    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                });
                file
            })
            .unwrap_or_default()
    }

    fn write(&self, file: &ShownFile) -> std::io::Result<()> {
        let directory = self.path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(directory)?;
        let bytes = serde_json::to_vec(file).map_err(std::io::Error::other)?;
        let temp = directory.join(format!(".{NOTICES_FILE}.{}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let result = (|| {
            let mut out = options.open(&temp)?;
            out.write_all(&bytes)?;
            out.sync_all()?;
            std::fs::rename(&temp, &self.path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key<'a>(home: &'a Path, kind: &'static str, version: u32) -> NoticeKey<'a> {
        NoticeKey {
            scope: "codex-pipe",
            home,
            kind,
            version,
        }
    }

    #[test]
    fn a_notice_shows_once_per_home_kind_and_version_and_only_its_digest_is_kept() {
        let state = tempfile::tempdir().unwrap();
        let homes = tempfile::tempdir().unwrap();
        let (one, two) = (homes.path().join("one"), homes.path().join("two"));
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        let store = NoticeStore::new(state.path());
        // Nothing is kept until a notice is recorded as shown.
        assert!(!store.shown(&key(&one, "chatgpt", 1)));
        assert!(!store.shown(&key(&one, "chatgpt", 1)));
        assert!(!state.path().join(NOTICES_FILE).exists());
        store.record(&key(&one, "chatgpt", 1));
        assert!(store.shown(&key(&one, "chatgpt", 1)));
        // Another home, kind or version shows again.
        for other in [
            key(&two, "chatgpt", 1),
            key(&one, "api_key_login", 1),
            key(&one, "chatgpt", 2),
        ] {
            assert!(!store.shown(&other));
            store.record(&other);
        }
        store.record(&key(&one, "chatgpt", 1));
        // Another process over the same state remembers.
        let again = NoticeStore::new(state.path());
        assert!(again.shown(&key(&one, "chatgpt", 1)));
        assert!(again.shown(&key(&two, "chatgpt", 1)));
        // The file holds shown-state only: digests, no path or kind.
        let path = state.path().join(NOTICES_FILE);
        let text = std::fs::read_to_string(&path).unwrap();
        let home = one.to_str().unwrap();
        assert!(!text.contains(home) && !text.contains("chatgpt"), "{text}");
        let file: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(file["shown"].as_array().unwrap().len(), 4);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // No temporary file is left behind.
        assert_eq!(std::fs::read_dir(state.path()).unwrap().count(), 1);
    }

    #[test]
    fn an_offered_notice_stays_due_until_a_client_has_it() {
        let state = tempfile::tempdir().unwrap();
        let home = state.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let offers = Offers::new(state.path());
        let pipe = key(&home, "chatgpt", 1);
        let session = NoticeKey {
            scope: "claude-session",
            ..key(&home, "subscription", 1)
        };
        assert!(offers.due(&pipe) && offers.due(&session));
        offers.offer("pipe notice", &pipe);
        offers.offer("pipe notice", &pipe);
        offers.offer("session notice", &session);
        // A preview without the notice records nothing.
        offers.delivered(&["something else".into()]);
        assert!(offers.due(&pipe) && offers.due(&session));
        offers.delivered(&["session notice".into()]);
        assert!(offers.due(&pipe) && !offers.due(&session));
        offers.delivered(&["pipe notice".into()]);
        assert!(!offers.due(&pipe));
        // Without state every notice is due every time.
        let bare = Offers::default();
        bare.offer("pipe notice", &pipe);
        bare.delivered(&["pipe notice".into()]);
        assert!(bare.due(&pipe));
    }

    #[test]
    fn a_damaged_store_reads_as_empty_and_an_unwritable_one_still_shows_once() {
        let state = tempfile::tempdir().unwrap();
        let home = state.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(state.path().join(NOTICES_FILE), b"{not json").unwrap();
        let store = NoticeStore::new(state.path());
        assert!(!store.shown(&key(&home, "chatgpt", 1)));
        store.record(&key(&home, "chatgpt", 1));
        assert!(NoticeStore::new(state.path()).shown(&key(&home, "chatgpt", 1)));
        // A state path that is a file can't hold the store: once per store.
        let blocked = state.path().join("blocked");
        std::fs::write(&blocked, b"").unwrap();
        let store = NoticeStore::new(&blocked);
        assert!(!store.shown(&key(&home, "chatgpt", 1)));
        store.record(&key(&home, "chatgpt", 1));
        assert!(store.shown(&key(&home, "chatgpt", 1)));
        assert!(!NoticeStore::new(&blocked).shown(&key(&home, "chatgpt", 1)));
    }
}
