//! The Claude gateway fallback's memory: the custom Claude endpoints that
//! refuse Quip's direct requests, whose chats use the claude CLI session
//! instead.
//!
//! A gateway whose upstream is Claude subscription logins serves Claude
//! Code's own requests but answers Quip's direct ones with a 503. When the
//! claude-session transport can serve the same configuration, the request
//! goes there ([`quip_models::wire::anthropic::RefusalFallback`]), and once
//! it is answered the choice is kept here, so later requests go there first.
//!
//! The memory lives in Quip's state, never in the settings file: one
//! owner-only JSON file, written by a temporary file and a rename and read
//! leniently (a missing or damaged file reads as empty, so the next request
//! tries the gateway again). Each entry holds labels only: the endpoint key
//! (a digest of the base URL), the host, where the credential comes from
//! (variable names and settings layers) and the Claude Code config dir's
//! label, never a credential or anything derived from one. An entry
//! applies only while all of them are unchanged: another endpoint,
//! credential source or config dir drops it, and so do a `/login` Recheck,
//! which asks Claude Code about its login again, and `quip provider check
//! claude`, which also reports it.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// The memory's file name under Quip's state directory.
pub const ROUTES_FILE: &str = "claude-gateway-routes.json";

/// The most endpoints kept; past it the oldest entries go.
const MAX_ROUTES: usize = 32;

/// The largest file read; anything larger reads as empty.
const MAX_FILE_BYTES: u64 = 64 * 1024;

/// What a remembered route applies to, as labels.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteKey {
    /// The endpoint key, a digest of the base URL.
    pub endpoint: String,
    /// Where the credential comes from, such as `ANTHROPIC_AUTH_TOKEN
    /// (user settings env)`.
    pub credential: String,
    /// The Claude Code config dir's label, such as `~/.claude`.
    pub config: String,
}

/// One gateway that refused Quip's direct requests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberedRoute {
    #[serde(flatten)]
    pub key: RouteKey,
    /// The gateway's host, for the notice and `quip provider check`.
    pub host: String,
    /// When a request first went through the claude CLI session, in
    /// milliseconds since the Unix epoch.
    pub since_ms: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RoutesFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    routes: Vec<RememberedRoute>,
}

/// The file's size and modification time: a change made by another
/// process, such as `quip provider check claude`, is read at the next look.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stamp(Option<(u64, SystemTime)>);

/// The daemon's view of the memory.
#[derive(Debug, Default)]
pub(crate) struct GatewayRoutes {
    /// `None` without Quip state: nothing is remembered, which only a test
    /// daemon sees.
    path: Option<PathBuf>,
    read: Mutex<(Stamp, Vec<RememberedRoute>)>,
}

impl GatewayRoutes {
    pub(crate) fn new(state: &Path) -> Self {
        Self {
            path: Some(state.join(ROUTES_FILE)),
            read: Mutex::default(),
        }
    }

    /// The file's stamp now; resolutions made under another one resolve
    /// again.
    pub(crate) fn stamp(&self) -> Stamp {
        self.path.as_deref().map_or(Stamp::default(), stamp)
    }

    /// The route remembered for `key`. An entry for the same endpoint with
    /// another credential source or config dir is dropped: what it was
    /// learned for changed.
    pub(crate) fn remembered(&self, key: &RouteKey) -> Option<RememberedRoute> {
        let path = self.path.as_deref()?;
        let routes = self.current(path);
        let found = routes.iter().find(|route| route.key == *key).cloned();
        if routes
            .iter()
            .any(|route| route.key.endpoint == key.endpoint && route.key != *key)
        {
            self.update(path, |routes| {
                routes.retain(|route| route.key.endpoint != key.endpoint || route.key == *key);
            });
        }
        found
    }

    /// Remembers that `host`, under `key`, refuses Quip's direct requests.
    pub(crate) fn remember(&self, key: &RouteKey, host: &str) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        self.update(path, |routes| {
            if routes.iter().any(|route| route.key == *key) {
                return;
            }
            routes.retain(|route| route.key.endpoint != key.endpoint);
            routes.push(RememberedRoute {
                key: key.clone(),
                host: host.to_owned(),
                since_ms: now_ms(),
            });
            while routes.len() > MAX_ROUTES {
                routes.remove(0);
            }
        });
    }

    /// Forgets the routes learned under the config dir labelled `config`:
    /// Claude Code was asked about its login again.
    pub(crate) fn forget_config(&self, config: &str) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        if self
            .current(path)
            .iter()
            .any(|route| route.key.config == config)
        {
            self.update(path, |routes| {
                routes.retain(|route| route.key.config != config)
            });
        }
    }

    fn current(&self, path: &Path) -> Vec<RememberedRoute> {
        let now = stamp(path);
        let mut read = self
            .read
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if read.0 != now || now == Stamp::default() {
            *read = (now, load(path).routes);
        }
        read.1.clone()
    }

    fn update(&self, path: &Path, change: impl FnOnce(&mut Vec<RememberedRoute>)) {
        let mut read = self
            .read
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut file = load(path);
        change(&mut file.routes);
        file.version = 1;
        // A memory that can't be written is kept by this daemon only; the
        // next one tries the gateway again.
        let routes = file.routes.clone();
        let _ = write(path, &file);
        *read = (stamp(path), routes);
    }
}

/// Removes the memory under `state` and returns what it held: `quip
/// provider check claude` reports it and starts the gateways over.
pub fn take_routes(state: &Path) -> Vec<RememberedRoute> {
    let path = state.join(ROUTES_FILE);
    let routes = load(&path).routes;
    let _ = std::fs::remove_file(&path);
    routes
}

/// The UTC date of `ms`, such as `2026-12-12`.
pub fn date_of(ms: u64) -> String {
    quip_models::wire::claude_session::utc_date(ms)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn stamp(path: &Path) -> Stamp {
    Stamp(
        std::fs::symlink_metadata(path)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .and_then(|metadata| Some((metadata.len(), metadata.modified().ok()?))),
    )
}

fn load(path: &Path) -> RoutesFile {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return RoutesFile::default();
    };
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return RoutesFile::default();
    }
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<RoutesFile>(&bytes).ok())
        .unwrap_or_default()
}

fn write(path: &Path, file: &RoutesFile) -> std::io::Result<()> {
    let directory = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(directory)?;
    if file.routes.is_empty() {
        return match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    let bytes = serde_json::to_vec_pretty(file).map_err(std::io::Error::other)?;
    let temp = directory.join(format!(".{ROUTES_FILE}.{}.tmp", std::process::id()));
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
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(endpoint: &str, credential: &str) -> RouteKey {
        RouteKey {
            endpoint: endpoint.into(),
            credential: credential.into(),
            config: "~/.claude".into(),
        }
    }

    #[test]
    fn a_route_survives_a_restart_and_goes_when_what_it_was_learned_for_changes() {
        let state = tempfile::tempdir().unwrap();
        let gateway = key(
            "0011223344556677",
            "ANTHROPIC_AUTH_TOKEN (user settings env)",
        );
        let routes = GatewayRoutes::new(state.path());
        assert_eq!(routes.remembered(&gateway), None);
        routes.remember(&gateway, "gateway.example");
        let text = std::fs::read_to_string(state.path().join(ROUTES_FILE)).unwrap();
        assert!(text.contains("gateway.example") && text.contains("ANTHROPIC_AUTH_TOKEN"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(state.path().join(ROUTES_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // Another daemon over the same state finds it.
        let restarted = GatewayRoutes::new(state.path());
        let found = restarted.remembered(&gateway).unwrap();
        assert_eq!(found.host, "gateway.example");
        // Another credential source for the endpoint drops it.
        let other = key("0011223344556677", "ANTHROPIC_API_KEY (shell)");
        assert_eq!(restarted.remembered(&other), None);
        assert_eq!(restarted.remembered(&gateway), None);
        assert!(!state.path().join(ROUTES_FILE).exists());

        // A Recheck of the config dir's login drops it too.
        restarted.remember(&gateway, "gateway.example");
        restarted.forget_config("~/.claude");
        assert_eq!(restarted.remembered(&gateway), None);

        // `quip provider check claude` takes what the file holds, and the
        // daemon sees the change.
        restarted.remember(&gateway, "gateway.example");
        let stamp = restarted.stamp();
        let taken = take_routes(state.path());
        assert_eq!(taken.len(), 1);
        assert_ne!(restarted.stamp(), stamp);
        assert_eq!(restarted.remembered(&gateway), None);
        assert!(take_routes(state.path()).is_empty());

        // A damaged file reads as empty.
        std::fs::write(state.path().join(ROUTES_FILE), b"{not json").unwrap();
        assert_eq!(GatewayRoutes::new(state.path()).remembered(&gateway), None);
    }
}
