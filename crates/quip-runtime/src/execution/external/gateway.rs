//! The Claude gateway fallback's memory: the custom Claude endpoints that
//! refuse Quip's direct requests, whose chats use the claude CLI session
//! instead, and the ones that have served Quip's direct requests, whose 503
//! is an outage.
//!
//! A gateway whose upstream is Claude subscription logins serves Claude
//! Code's own requests but answers Quip's direct ones with a 503. When the
//! claude-session transport can serve the same configuration, the request
//! goes there ([`quip_models::wire::anthropic::RefusalFallback`]), and once
//! it is answered the choice is kept here, so later requests go there first.
//! An endpoint that answered a direct request is kept here too, so after a
//! restart its first 503 is still an outage, never a refusal.
//!
//! The memory lives in Quip's state, never in the settings file: one
//! owner-only JSON file, written by a temporary file and a rename and read
//! leniently (a missing or damaged file reads as empty, so the next request
//! tries the gateway again). Each entry holds labels only: the endpoint key
//! (a digest of the base URL), the host, where the credential comes from
//! (variable names and settings layers) and the Claude Code config dir's
//! label, never a credential or anything derived from one. A route applies
//! only to its own endpoint, credential source and config dir, and only for
//! [`ROUTE_TTL`] after the direct path last refused: then the next request
//! tries the gateway directly once more, which renews the route if it still
//! refuses and drops it if it answers. A `/login` Recheck, a claude-session
//! step refused for its login and `quip provider check claude` drop it too.

use super::checks::{Level, ProviderCheck};
use super::codex::off_the_worker;
use super::report::ClaudeReport;
use quip_external_config::claude::{
    credentials::{ClaudeCredentials, Verdict},
    transport::{LoginKind, TransportPolicy, TransportSetting},
};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

/// An auth token alone on a custom endpoint often belongs to a gateway
/// that accepts only the real CLI. Decide before building an HTTP client,
/// including for provider checks. Other bearer sources (profiles, helpers)
/// and API keys keep their usual routing.
pub(super) fn login_kind(resolved: &ClaudeCredentials, policy: &TransportPolicy) -> LoginKind {
    if policy.transport != TransportSetting::Direct
        && let Verdict::Ready(endpoint) = &resolved.verdict
        && !endpoint.base_url.is_first_party()
        && endpoint.auth.api_key.is_none()
        && endpoint
            .auth
            .bearer
            .as_ref()
            .is_some_and(|slot| slot.origin.variable == "ANTHROPIC_AUTH_TOKEN")
    {
        LoginKind::Gateway
    } else {
        resolved.login_kind()
    }
}

/// The memory's file name under Quip's state directory.
pub const ROUTES_FILE: &str = "claude-gateway-routes.json";

/// How long a remembered route stands after the direct path last refused:
/// a refusal that was an outage after all heals within a day.
pub const ROUTE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// The most routes, and the most served endpoints, kept; past it the
/// oldest entries go.
const MAX_ENTRIES: usize = 32;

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

impl RouteKey {
    /// The credential label of `slots`, as a route key holds it.
    pub(crate) fn credential_of(slots: &[quip_types::CredentialSlot]) -> String {
        slots
            .iter()
            .map(|slot| format!("{} ({})", slot.source, slot.layer))
            .collect::<Vec<_>>()
            .join(", ")
    }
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
    /// When the direct path last refused, in milliseconds since the Unix
    /// epoch: the route stands for [`ROUTE_TTL`] after it.
    #[serde(default)]
    pub checked_ms: u64,
}

impl RememberedRoute {
    /// Whether the route still stands at `now_ms`.
    pub fn stands(&self, now_ms: u64) -> bool {
        u128::from(now_ms.saturating_sub(self.checked_ms)) < ROUTE_TTL.as_millis()
    }
}

/// An endpoint that served one of Quip's direct requests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Served {
    /// The endpoint key.
    endpoint: String,
    /// When it was first seen, in milliseconds since the Unix epoch.
    since_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RoutesFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    routes: Vec<RememberedRoute>,
    #[serde(default)]
    served: Vec<Served>,
}

/// The file's size and modification time: a change made by another
/// process, such as `quip provider check claude`, is read at the next look.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stamp(Option<(u64, SystemTime)>);

/// A view of the memory under one state directory.
#[derive(Debug, Default)]
pub(crate) struct GatewayRoutes {
    /// `None` without Quip state: nothing is remembered, which only a test
    /// daemon sees.
    path: Option<PathBuf>,
    read: Mutex<(Stamp, RoutesFile)>,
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

    /// The route remembered for `key` that still stands.
    pub(crate) fn remembered(&self, key: &RouteKey) -> Option<RememberedRoute> {
        let now = now_ms();
        self.current()?
            .routes
            .into_iter()
            .find(|route| route.key == *key && route.stands(now))
    }

    /// Remembers that `host`, under `key`, refuses Quip's direct requests,
    /// or renews the route when the direct path refused again.
    pub(crate) fn remember(&self, key: &RouteKey, host: &str) {
        let now = now_ms();
        self.update(|file| {
            if let Some(route) = file.routes.iter_mut().find(|route| route.key == *key) {
                route.checked_ms = now;
                host.clone_into(&mut route.host);
            } else {
                file.routes.push(RememberedRoute {
                    key: key.clone(),
                    host: host.to_owned(),
                    since_ms: now,
                    checked_ms: now,
                });
            }
            trim(&mut file.routes);
        });
    }

    /// Whether the endpoint keyed `endpoint` has served Quip's direct
    /// requests.
    pub(crate) fn served_before(&self, endpoint: &str) -> bool {
        self.current()
            .is_some_and(|file| file.served.iter().any(|served| served.endpoint == endpoint))
    }

    /// The endpoint keyed `endpoint` served a direct request: its 503 is an
    /// outage from now on, and a route that sent its requests elsewhere
    /// goes.
    pub(crate) fn served(&self, key: &RouteKey) {
        let endpoint = key.endpoint.as_str();
        let known = self.current().is_none_or(|file| {
            file.served.iter().any(|served| served.endpoint == endpoint)
                && !file.routes.iter().any(|route| route.key == *key)
        });
        if known {
            return;
        }
        let now = now_ms();
        self.update(|file| {
            file.routes.retain(|route| route.key != *key);
            if !file.served.iter().any(|served| served.endpoint == endpoint) {
                file.served.push(Served {
                    endpoint: endpoint.to_owned(),
                    since_ms: now,
                });
            }
            trim(&mut file.served);
        });
    }

    /// Forgets the routes learned under the config dir labelled `config`:
    /// Claude Code was asked about its login again, or a step there was
    /// refused for its login.
    pub(crate) fn forget_config(&self, config: &str) {
        if self
            .current()
            .is_some_and(|file| file.routes.iter().any(|route| route.key.config == config))
        {
            self.update(|file| file.routes.retain(|route| route.key.config != config));
        }
    }

    /// The routes remembered for `endpoint` under `config`, whatever the
    /// credential source, standing or not.
    pub(crate) fn routes_for(&self, endpoint: &str, config: &str) -> Vec<RememberedRoute> {
        self.current().map_or_else(Vec::new, |file| {
            file.routes
                .into_iter()
                .filter(|route| route.key.endpoint == endpoint && route.key.config == config)
                .collect()
        })
    }

    /// Reset just the checked route. A different login or host can
    /// still require the CLI even if it shares this config directory.
    fn take_for(&self, key: &RouteKey) -> (Vec<RememberedRoute>, bool) {
        let mut taken = self.routes_for(&key.endpoint, &key.config);
        taken.retain(|route| route.key == *key);
        let served = self.served_before(&key.endpoint);
        if !taken.is_empty() || served {
            self.update(|file| {
                file.routes.retain(|route| route.key != *key);
                file.served.retain(|entry| entry.endpoint != key.endpoint);
            });
        }
        (taken, served)
    }

    /// The `providers.claude.route` lines for `report`'s configuration ([`claude_gateway_lines`]).
    pub(crate) fn lines(&self, report: &ClaudeReport, reset: bool) -> Vec<ProviderCheck> {
        let Some((key, host)) = report.gateway_key() else {
            return Vec::new();
        };
        if !report.allows_gateway_session()
            && self.remembered(&key).is_some()
            && report.auto_gateway()
        {
            return vec![ProviderCheck {
                name: "providers.claude.route",
                level: Level::Notice,
                detail: format!(
                    "Claude gateway {host} requires the Claude CLI session. The saved route is unchanged."
                ),
            }];
        }
        if report.gateway_blocked() {
            return vec![ProviderCheck {
                name: "providers.claude.route",
                level: Level::Notice,
                detail: format!(
                    "Claude gateway {host} requires the Claude CLI session. Fix its reported problem before retrying."
                ),
            }];
        }
        let routes = if reset {
            self.take_for(&key).0
        } else {
            self.routes_for(&key.endpoint, &key.config)
        };
        let now = now_ms();
        let mut lines: Vec<ProviderCheck> = routes
            .into_iter()
            .filter(|route| route.key == key && report.allows_gateway_session())
            .map(|route| ProviderCheck {
                name: "providers.claude.route",
                level: Level::Notice,
                detail: if reset {
                    format!(
                        "Claude gateway {host} refused Quip's direct requests, so its requests \
                         have gone through the claude CLI session since {since}; this check \
                         reset that, and the next request tries {host} directly again",
                        host = route.host,
                        since = date_of(route.since_ms),
                    )
                } else if route.stands(now) {
                    format!(
                        "Claude gateway {host} refuses Quip's direct requests, so its requests \
                         go through the claude CLI session (since {since}); `quip provider \
                         check claude` resets that",
                        host = route.host,
                        since = date_of(route.since_ms),
                    )
                } else {
                    format!(
                        "Claude gateway {host} refused Quip's direct requests on {checked}; \
                         the next request tries it directly again",
                        host = route.host,
                        checked = date_of(route.checked_ms),
                    )
                },
            })
            .collect();
        if lines.is_empty()
            && let Some(reason) = report.gateway_fallback_missing()
        {
            lines.push(ProviderCheck {
                name: "providers.claude.route",
                level: Level::Notice,
                detail: format!(
                    "{host} is not Anthropic's API, and a models request can't tell whether it \
                     refuses Quip's Messages requests; if it does, Quip can't send them through \
                     the claude CLI session instead ({reason})"
                ),
            });
        }
        lines
    }

    /// The file as it is now, or `None` without Quip state.
    fn current(&self) -> Option<RoutesFile> {
        let path = self.path.as_deref()?;
        let now = stamp(path);
        let mut read = self
            .read
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if read.0 != now || now == Stamp::default() {
            *read = (now, load(path));
        }
        Some(read.1.clone())
    }

    /// Changes the file, off the Tokio worker: a write syncs to disk.
    fn update(&self, change: impl FnOnce(&mut RoutesFile)) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let mut read = self
            .read
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut file = load(path);
        change(&mut file);
        file.version = 1;
        // A memory that can't be written is kept by this daemon only; the
        // next one starts over.
        let _ = off_the_worker(|| write(path, &file));
        *read = (stamp(path), file);
    }
}

/// The `providers.claude.route` lines for `report`'s configuration, from
/// the memory under `state`: a remembered route, which `reset` drops
/// together with the fact that the endpoint served Quip, so it starts
/// over, and a note when the endpoint isn't Anthropic's API and no
/// fallback could take its refusals. `quip provider show` and `quip doctor`
/// report; `quip provider check` and the daemon's Recheck reset.
pub fn claude_gateway_lines(
    report: &ClaudeReport,
    state: &Path,
    reset: bool,
) -> Vec<ProviderCheck> {
    GatewayRoutes::new(state).lines(report, reset)
}

/// The route remembered for `report`'s configuration under `state` that
/// stands now: a chat started here sends its requests through the claude
/// CLI session. Reads only.
pub fn claude_gateway_route(report: &ClaudeReport, state: &Path) -> Option<RememberedRoute> {
    if !report.auto_gateway() {
        return None;
    }
    let (key, _) = report.gateway_key()?;
    GatewayRoutes::new(state).remembered(&key)
}

/// Drops the oldest entries past [`MAX_ENTRIES`].
fn trim<T>(entries: &mut Vec<T>) {
    let excess = entries.len().saturating_sub(MAX_ENTRIES);
    entries.drain(..excess);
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
    if file.routes.is_empty() && file.served.is_empty() {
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
    fn a_route_survives_a_restart_and_applies_only_to_what_it_was_learned_for() {
        let state = tempfile::tempdir().unwrap();
        let file = state.path().join(ROUTES_FILE);
        let gateway = key(
            "0011223344556677",
            "ANTHROPIC_AUTH_TOKEN (user settings env)",
        );
        let routes = GatewayRoutes::new(state.path());
        assert_eq!(routes.remembered(&gateway), None);
        routes.remember(&gateway, "gateway.example");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("gateway.example") && text.contains("ANTHROPIC_AUTH_TOKEN"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // Another daemon over the same state finds it.
        let restarted = GatewayRoutes::new(state.path());
        let found = restarted.remembered(&gateway).unwrap();
        assert_eq!(found.host, "gateway.example");
        // Another credential source for the endpoint has none of its own,
        // and leaves this one in place.
        let other = key("0011223344556677", "ANTHROPIC_API_KEY (shell)");
        assert_eq!(restarted.remembered(&other), None);
        restarted.remember(&other, "gateway.example");
        assert!(restarted.remembered(&gateway).is_some());
        assert!(restarted.remembered(&other).is_some());

        // A Recheck of the config dir's login, or a step refused for it,
        // drops both.
        restarted.forget_config("~/.claude");
        assert_eq!(restarted.remembered(&gateway), None);
        assert_eq!(restarted.remembered(&other), None);
        assert!(!file.exists());

        // A damaged file reads as empty.
        std::fs::write(&file, b"{not json").unwrap();
        assert_eq!(GatewayRoutes::new(state.path()).remembered(&gateway), None);
    }

    /// A route stands for a day after the direct path last refused; then
    /// the gateway is tried directly again, and a refusal renews it while
    /// keeping the date it began.
    #[test]
    fn a_route_lapses_after_a_day_and_a_new_refusal_renews_it() {
        let state = tempfile::tempdir().unwrap();
        let gateway = key("0011223344556677", "ANTHROPIC_AUTH_TOKEN (environment)");
        let day = ROUTE_TTL.as_millis() as u64;
        let old = now_ms() - day - 1_000;
        let file = RoutesFile {
            version: 1,
            routes: vec![RememberedRoute {
                key: gateway.clone(),
                host: "gateway.example".into(),
                since_ms: old - day,
                checked_ms: old,
            }],
            served: Vec::new(),
        };
        write(&state.path().join(ROUTES_FILE), &file).unwrap();
        let routes = GatewayRoutes::new(state.path());
        assert_eq!(routes.remembered(&gateway), None);
        assert_eq!(
            routes.routes_for(&gateway.endpoint, &gateway.config).len(),
            1
        );
        routes.remember(&gateway, "gateway.example");
        let renewed = routes.remembered(&gateway).unwrap();
        assert_eq!(renewed.since_ms, old - day);
        assert!(renewed.checked_ms > old);
    }

    /// An endpoint that served a direct request is remembered across a
    /// restart, which drops a route it had; a reset of one configuration
    /// takes only that configuration's routes, and the served fact.
    #[test]
    fn a_served_endpoint_is_remembered_and_a_reset_takes_only_its_configuration() {
        let state = tempfile::tempdir().unwrap();
        let gateway = key("0011223344556677", "ANTHROPIC_AUTH_TOKEN (environment)");
        let elsewhere = key("8899aabbccddeeff", "ANTHROPIC_AUTH_TOKEN (environment)");
        let routes = GatewayRoutes::new(state.path());
        routes.remember(&gateway, "gateway.example");
        routes.remember(&elsewhere, "elsewhere.example");
        let other_login = key(&gateway.endpoint, "ANTHROPIC_API_KEY (environment)");
        routes.remember(&other_login, "gateway.example");
        assert!(!routes.served_before(&gateway.endpoint));
        routes.served(&gateway);

        let restarted = GatewayRoutes::new(state.path());
        assert!(restarted.served_before(&gateway.endpoint));
        assert!(!restarted.served_before(&elsewhere.endpoint));
        assert_eq!(restarted.remembered(&gateway), None);
        assert!(restarted.remembered(&elsewhere).is_some());
        // Serving again changes nothing on disk.
        let stamp = restarted.stamp();
        restarted.served(&gateway);
        assert_eq!(restarted.stamp(), stamp);

        let (taken, served) = restarted.take_for(&gateway);
        assert!(taken.is_empty() && served);
        assert!(!restarted.served_before(&gateway.endpoint));
        assert!(restarted.remembered(&elsewhere).is_some());
        let (taken, served) = restarted.take_for(&RouteKey {
            config: "~/other".into(),
            ..elsewhere.clone()
        });
        assert!(taken.is_empty() && !served);
        let (taken, _) = restarted.take_for(&elsewhere);
        assert_eq!(taken.len(), 1);
        assert!(restarted.remembered(&other_login).is_some());
        assert_eq!(restarted.take_for(&other_login).0.len(), 1);
        assert!(!state.path().join(ROUTES_FILE).exists());
    }
}
