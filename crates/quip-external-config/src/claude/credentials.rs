//! Claude credential selection (EP §4.2.4), behind the `credentials`
//! feature.
//!
//! The credential `env` names below come from the snapshot and the user and
//! managed settings layers, merged as Claude Code merges them: settings beat
//! the shell, managed beats user, and an empty string removes a variable.
//! While `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST` is truthy in the snapshot,
//! the provider, endpoint and credential names come from the snapshot only.
//! Project layers are never read.
//!
//! [`resolve`] then decides, in order:
//!
//! 1. a cloud provider switch: `Unsupported(claude.cloud_provider)`;
//! 2. the two header slots, filled independently: `Authorization: Bearer`
//!    from `ANTHROPIC_AUTH_TOKEN`, `x-api-key` from `ANTHROPIC_API_KEY`;
//! 3. the OAuth-shape guard on every filled slot:
//!    `Refused(claude.oauth_shaped_token)` (and, at step 6, on every custom
//!    header value);
//! 4. `apiKeyHelper` (EP §4.2.5), from the highest user or managed layer
//!    that sets it, fills each slot the environment leaves empty with one
//!    [`CommandCredential`]; a relative helper is
//!    `Unsupported(claude.helper_relative)`;
//! 5. with neither slot: `CLAUDE_CODE_OAUTH_TOKEN` gives
//!    `Unsupported(claude.setup_token)`; an Anthropic profile
//!    (`ANTHROPIC_PROFILE`, then complete workload identity federation, then
//!    the active or default profile on disk) fills the bearer slot with the
//!    token `ant auth print-credentials --access-token` prints (EP §4.4), or
//!    gives `NotConfigured(claude.ant_missing)` when `ant` isn't on `PATH`; a
//!    federation rule without the rest of its set gives
//!    `NotConfigured(claude.federation_incomplete)`; anything else gives
//!    `NotConfigured(claude.no_usable_credential)`. A profile on disk gives
//!    `claude.no_usable_credential` too, holding what it would give in
//!    [`ClaudeCredentials::profile`]: Claude Code prefers its own claude.ai
//!    login to it, which only `claude auth status` can tell (EP §4.2.4);
//! 6. the base URL (`ANTHROPIC_BASE_URL`, else a profile's own `base_url`,
//!    else the first-party API), custom headers, betas, transport variables
//!    and billing.
//!
//! Resolution runs no command: a command slot holds a
//! [`CredentialValue::Command`] on its own entry, which the daemon moves
//! onto its [`crate::command::CredentialCache`], and the request path runs
//! it.
//!
//! A check (`claude auth status --json`) can then refine
//! `claude.no_usable_credential` with [`ClaudeCredentials::refine`]: an
//! explicit one always, the route path only for a profile on disk.
//! [`ClaudeCredentials::login_kind`] and
//! [`ClaudeCredentials::session_user_settings`] feed the transport rule.
//!
//! Nothing here implements `Serialize` or `Clone`; values leave only through
//! [`Secret::expose`].
//!
//! [`CommandCredential`]: crate::command::CommandCredential

use super::auth_status::{AuthStatus, AuthStatusError, LoginState};
use super::env::{ClaudeEnv, EnvSource, IGNORED_WHEN_MANAGED_BY_HOST, effective, managed_by_host};
use super::settings::{ClaudeLayerKind, ClaudeSettings, JsString, plain_label};
use super::transport::LoginKind;
use crate::{
    EnvView, FileKind, Fs, Notice, Platform, Secret,
    command::{self, CommandCredential, CommandSpec, CredentialValue, HelperRefusal},
    guidance, home_dir,
    scrub::{HEADER_SECRET_NAMES, Scrubber, URL_SECRET_NAMES, is_secret_name, url_credentials},
};
use quip_secrets::Credentials;
use serde::de::{DeserializeSeed, Deserializer};
use std::{collections::BTreeMap, fmt, path::Path};

/// Credential, endpoint and transport names read under the feature, with
/// the Anthropic SDK's profile and workload identity federation variables,
/// which `ant` reads as Claude Code's SDK does.
pub const CREDENTIAL_ENV_NAMES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_BETAS",
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_FEDERATION_RULE_ID",
    "ANTHROPIC_ORGANIZATION_ID",
    "ANTHROPIC_IDENTITY_TOKEN_FILE",
    "ANTHROPIC_IDENTITY_TOKEN",
    "ANTHROPIC_WORKSPACE_ID",
    "ANTHROPIC_SERVICE_ACCOUNT_ID",
    "ANTHROPIC_CONFIG_DIR",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "CLAUDE_CODE_CLIENT_CERT",
    "CLAUDE_CODE_CLIENT_KEY",
    "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE",
];

/// The transport variables (EP §4.2.2 step 5): proxies, extra roots and the
/// client certificate. They never come from a project layer.
pub const TRANSPORT_ENV_NAMES: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "CLAUDE_CODE_CLIENT_CERT",
    "CLAUDE_CODE_CLIENT_KEY",
    "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE",
];

/// The first-party endpoint.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// The prefix of claude.ai OAuth tokens, an observed convention.
pub const OAUTH_TOKEN_PREFIX: &str = "sk-ant-oat";

/// Whether a credential or header value holds a claude.ai OAuth token. The
/// prefix counts anywhere in the value, so leading whitespace (which servers
/// strip from a header value) or a word such as `Bearer` before it doesn't
/// hide the token.
pub fn is_oauth_shaped(value: &str) -> bool {
    value.contains(OAUTH_TOKEN_PREFIX)
}

/// Headers `ANTHROPIC_CUSTOM_HEADERS` may not set.
const REFUSED_HEADERS: &[&str] = &[
    "authorization",
    "x-api-key",
    "content-type",
    "host",
    "content-length",
];

/// One layer's credential `env` entries and its `apiKeyHelper` command.
#[derive(Default)]
pub struct SecretEnv {
    values: BTreeMap<&'static str, Secret>,
    helper: Option<Secret>,
}

impl SecretEnv {
    pub(crate) fn insert(&mut self, name: &'static str, value: Secret) {
        self.values.insert(name, value);
    }

    /// Forgets the `env` entries, for a later `env` object; the helper
    /// stays.
    pub(crate) fn clear(&mut self) {
        self.values.clear();
    }

    pub(crate) fn set_helper(&mut self, helper: Option<Secret>) {
        self.helper = helper;
    }

    pub fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.values.keys().copied()
    }

    /// The layer's `apiKeyHelper` command.
    pub fn helper(&self) -> Option<&Secret> {
        self.helper.as_ref()
    }
}

impl fmt::Debug for SecretEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretEnv")
            .field("names", &self.values.keys().collect::<Vec<_>>())
            .field("helper", &self.helper.is_some())
            .finish()
    }
}

/// The credential entries of the applied user and managed layers.
#[derive(Debug, Default)]
pub struct SecretLayers {
    pub user: Option<SecretEnv>,
    pub managed: Option<SecretEnv>,
}

impl SecretLayers {
    pub(crate) fn set(&mut self, kind: ClaudeLayerKind, env: SecretEnv) {
        match kind {
            ClaudeLayerKind::User => self.user = Some(env),
            ClaudeLayerKind::Managed => self.managed = Some(env),
        }
    }

    fn layers(&self) -> impl Iterator<Item = (EnvSource, &SecretEnv)> {
        [
            (EnvSource::UserSettings, self.user.as_ref()),
            (EnvSource::ManagedSettings, self.managed.as_ref()),
        ]
        .into_iter()
        .filter_map(|(source, env)| env.map(|env| (source, env)))
    }
}

/// Reads a JSON value into a secret, converted as Claude Code converts an
/// `env` value (`settings::JsString`). Also gives whether the value was a
/// string, number or boolean.
pub(crate) struct SecretSeed;

impl<'de> DeserializeSeed<'de> for SecretSeed {
    type Value = (Secret, bool);
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        let mut text = zeroize::Zeroizing::new(String::new());
        let plain = JsString::new(&mut text).deserialize(deserializer)?;
        Ok((Secret::new(&text), plain))
    }
}

/// The [`Origin::variable`] of a slot `apiKeyHelper` fills; its source is
/// the settings layer that sets the helper.
pub const HELPER_ORIGIN: &str = "apiKeyHelper";
/// The [`Origin::variable`] of a slot the `ant` CLI's token fills; its
/// source is where the profile came from.
pub const ANT_ORIGIN: &str = "ant";
/// The [`Origin::variable`] of a base URL from an Anthropic profile's
/// settings (`configs/<name>.json`); its source is where the profile came
/// from.
pub const PROFILE_BASE_URL_ORIGIN: &str = "base_url";

/// Where a credential or endpoint value came from: a variable name and a
/// source, never the value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Origin {
    pub variable: &'static str,
    pub source: EnvSource,
}

impl Origin {
    /// `ANTHROPIC_AUTH_TOKEN from the env block of user settings`,
    /// `apiKeyHelper in user settings`, `ant auth print-credentials`, or
    /// `base_url of the Anthropic profile`.
    pub fn label(&self) -> String {
        match self.variable {
            HELPER_ORIGIN => format!("apiKeyHelper in {}", self.layer_label()),
            ANT_ORIGIN => command::ANT_LABEL.to_owned(),
            PROFILE_BASE_URL_ORIGIN => "base_url of the Anthropic profile".to_owned(),
            _ => format!("{} from {}", self.variable, self.source.label()),
        }
    }

    /// The short form provider surfaces show next to the variable name:
    /// `user settings env`, or `user settings` for a helper, `ant CLI` for
    /// the `ant` token and `Anthropic profile` for a profile's base URL.
    pub fn layer_label(&self) -> &'static str {
        match (self.variable, self.source) {
            (HELPER_ORIGIN, EnvSource::ManagedSettings) => "managed settings",
            (HELPER_ORIGIN, _) => "user settings",
            (ANT_ORIGIN, _) => "ant CLI",
            (PROFILE_BASE_URL_ORIGIN, _) => "Anthropic profile",
            (_, source) => source.layer_label(),
        }
    }
}

/// The merged credential variables.
pub struct CredentialEnv {
    values: BTreeMap<&'static str, (Secret, EnvSource)>,
}

impl CredentialEnv {
    /// Merges the snapshot and the layers for [`CREDENTIAL_ENV_NAMES`].
    pub fn merge(snapshot: &EnvView, layers: &SecretLayers) -> Self {
        let host_managed = managed_by_host(snapshot);
        let mut values = BTreeMap::new();
        for &name in CREDENTIAL_ENV_NAMES {
            if let Some(value) = snapshot.get(name).filter(|value| !value.is_empty()) {
                values.insert(name, (Secret::new(value), EnvSource::Shell));
            }
        }
        for (source, layer) in layers.layers() {
            for (name, value) in &layer.values {
                if host_managed && IGNORED_WHEN_MANAGED_BY_HOST.contains(name) {
                    continue;
                }
                if value.is_empty() {
                    values.remove(name);
                } else {
                    values.insert(name, (value.duplicate(), source));
                }
            }
        }
        Self { values }
    }

    pub fn get(&self, name: &str) -> Option<(&Secret, Origin)> {
        self.values
            .get_key_value(name)
            .map(|(variable, (secret, source))| {
                (
                    secret,
                    Origin {
                        variable,
                        source: *source,
                    },
                )
            })
    }

    fn take(&mut self, name: &str) -> Option<(Secret, Origin)> {
        let (variable, (secret, source)) = self.values.remove_entry(name)?;
        Some((secret, Origin { variable, source }))
    }

    pub fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.values.keys().copied()
    }
}

impl fmt::Debug for CredentialEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.values.iter().map(|(name, (_, source))| (name, source)))
            .finish()
    }
}

/// Everything Claude resolution reads, loaded once.
#[derive(Debug)]
pub struct ClaudeConfig {
    pub settings: ClaudeSettings,
    pub env: ClaudeEnv,
    pub secrets: SecretLayers,
}

impl ClaudeConfig {
    pub fn load(fs: &dyn Fs, config_dir: &Path, platform: Platform, snapshot: &EnvView) -> Self {
        let (settings, secrets) =
            ClaudeSettings::load_with_secrets(fs, config_dir, platform, snapshot);
        let env = effective(snapshot, &settings);
        Self {
            settings,
            env,
            secrets,
        }
    }

    /// Recheck the applied configuration before starting a CLI that reads
    /// these files itself. Compare the credential values only in memory.
    pub fn still_current(
        &self,
        fs: &dyn Fs,
        dir: &Path,
        platform: Platform,
        snapshot: &EnvView,
    ) -> bool {
        let (settings, secrets) = ClaudeSettings::load_with_secrets(fs, dir, platform, snapshot);
        if self.settings != settings {
            return false;
        }
        let mut fresh = secrets.layers();
        for (source, before) in self.secrets.layers() {
            let Some((layer, now)) = fresh.next() else {
                return false;
            };
            if source != layer
                || before.helper().map(Secret::value) != now.helper().map(Secret::value)
                || before.values.len() != now.values.len()
                || before.values.iter().any(|(name, value)| {
                    !now.values
                        .get(name)
                        .is_some_and(|current| current.matches(value.value()))
                })
            {
                return false;
            }
        }
        fresh.next().is_none()
    }

    /// The scrubber for this resolution's command stderr and error text
    /// (EP §10.4): the snapshot's known secrets and every credential, proxy
    /// and header value in the env blocks of the settings layers Quip
    /// applied, whether or not the merge used it.
    pub fn scrubber<'a>(&'a self, snapshot: &'a EnvView) -> Scrubber<'a> {
        let mut scrubber = Scrubber::from_env(snapshot);
        for (_, layer) in self.secrets.layers() {
            for (name, value) in &layer.values {
                scrubber.add_env(name, value.value());
            }
        }
        scrubber
    }

    /// The credential values a chat's redactor removes from tool and `!`
    /// command output (EP §10.3), whatever the resolution decides, so a
    /// disabled provider, a refused or unsupported credential and one a
    /// request never sends are covered too:
    ///
    /// - every credential in the env blocks of the settings layers Quip
    ///   applied, whether or not the merge used it;
    /// - there and in the snapshot, the password of an endpoint or proxy URL
    ///   and its query values named like credentials, and each
    ///   `ANTHROPIC_CUSTOM_HEADERS` value whose header carries a credential
    ///   (`quip_secrets::is_credential_header`). Routing and tag headers stay
    ///   in tool output, which can hold a file the model edits next.
    ///
    /// The snapshot's credential variables are left to the redactor's own
    /// name rule. The values stay inside the returned set.
    pub fn redaction_credentials(&self, snapshot: &EnvView) -> Credentials {
        let mut credentials = Credentials::new();
        for (name, value) in snapshot.iter() {
            if let (Some(name), Some(value)) = (name.to_str(), value.to_str()) {
                add_redaction(&mut credentials, name, value, false);
            }
        }
        for (_, layer) in self.secrets.layers() {
            for (name, value) in &layer.values {
                add_redaction(&mut credentials, name, value.value(), true);
            }
        }
        credentials
    }
}

/// Variables whose names look like credentials but whose values are paths
/// to a file that holds one.
const CREDENTIAL_FILE_NAMES: [&str; 2] =
    ["CLAUDE_CODE_CLIENT_KEY", "ANTHROPIC_IDENTITY_TOKEN_FILE"];

/// Adds one variable's credential values: the whole value for a credential
/// name when `whole`, URL passwords and credential query values, and
/// credential header values. `CLAUDE_CODE_CLIENT_KEY` and
/// `ANTHROPIC_IDENTITY_TOKEN_FILE` name files, so their paths are not
/// credentials.
pub(crate) fn add_redaction(credentials: &mut Credentials, name: &str, value: &str, whole: bool) {
    if whole && is_secret_name(name) && !CREDENTIAL_FILE_NAMES.contains(&name) {
        credentials.add(name, value);
    }
    if URL_SECRET_NAMES.contains(&name) {
        for part in url_credentials(value) {
            credentials.add(name, part);
        }
    }
    if HEADER_SECRET_NAMES.contains(&name) {
        for line in value.lines() {
            if let Some((header, header_value)) = line.split_once(':') {
                credentials.add_header(name, header.trim(), header_value.trim());
            }
        }
    }
}

/// One filled header slot.
#[derive(Debug)]
pub struct Credential {
    pub value: CredentialValue,
    pub origin: Origin,
}

impl Credential {
    /// A slot an environment value fills.
    pub fn fixed(secret: Secret, origin: Origin) -> Self {
        Self {
            value: CredentialValue::Fixed(secret),
            origin,
        }
    }
}

/// The two independent header slots.
#[derive(Debug, Default)]
pub struct AuthPlan {
    /// `Authorization: Bearer`.
    pub bearer: Option<Credential>,
    /// `x-api-key`.
    pub api_key: Option<Credential>,
}

/// The credential kind for labels, cross-checks and the transport rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialKind {
    ApiKey,
    AuthToken,
    Both,
}

impl AuthPlan {
    /// Whether a slot comes from the `apiKeyHelper` of user settings, which
    /// Claude Code runs only when it loads them.
    pub fn user_helper(&self) -> bool {
        [&self.bearer, &self.api_key]
            .into_iter()
            .flatten()
            .any(|slot| {
                slot.origin.variable == HELPER_ORIGIN
                    && slot.origin.source == EnvSource::UserSettings
            })
    }

    /// Moves the slots' commands onto `cache`'s shared entries.
    pub fn share(&mut self, cache: &command::CredentialCache) {
        for slot in [&mut self.bearer, &mut self.api_key].into_iter().flatten() {
            slot.value.share(cache);
        }
    }

    /// The commands the slots run, each once.
    pub fn commands(&self) -> Vec<&CommandCredential> {
        let mut commands: Vec<&CommandCredential> = Vec::new();
        for slot in [&self.bearer, &self.api_key].into_iter().flatten() {
            if let Some(command) = slot.value.command()
                && !commands.iter().any(|known| known.same_entry(command))
            {
                commands.push(command);
            }
        }
        commands
    }

    pub fn kind(&self) -> Option<CredentialKind> {
        match (&self.bearer, &self.api_key) {
            (Some(_), Some(_)) => Some(CredentialKind::Both),
            (Some(_), None) => Some(CredentialKind::AuthToken),
            (None, Some(_)) => Some(CredentialKind::ApiKey),
            (None, None) => None,
        }
    }
}

/// A base URL with userinfo, query and fragment removed.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct BaseUrl {
    pub scheme: &'static str,
    /// Lower case; IPv6 addresses in brackets.
    pub host: String,
    pub port: Option<u16>,
    /// Without a trailing slash; empty for the root.
    pub path: String,
}

impl BaseUrl {
    /// Parses an `http` or `https` URL. `None` when it is anything else.
    ///
    /// A backslash anywhere is refused: WHATWG URLs, which Claude Code's
    /// runtime uses, read `\` as `/` in http and https URLs, so
    /// `https://gw.example\@api.anthropic.com` names `gw.example` there. A
    /// userinfo byte outside RFC 3986's set (unreserved, sub-delims, `:`,
    /// `%`, and `@` before the last one) is refused too.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.contains('\\') {
            return None;
        }
        let (scheme, rest) = value.split_once("://")?;
        let scheme = match scheme.to_ascii_lowercase().as_str() {
            "https" => "https",
            "http" => "http",
            _ => return None,
        };
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..end];
        let authority = match authority.rsplit_once('@') {
            Some((userinfo, host)) => {
                let plain = userinfo
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:%@".contains(&b));
                if !plain {
                    return None;
                }
                host
            }
            None => authority,
        };
        let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
            let (address, after) = inner.split_once(']')?;
            if address.is_empty()
                || !address
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
            {
                return None;
            }
            (
                format!("[{}]", address.to_ascii_lowercase()),
                after.strip_prefix(':'),
            )
        } else {
            let (host, port) = match authority.rsplit_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            };
            if host.is_empty()
                || !host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            {
                return None;
            }
            (host.trim_end_matches('.').to_ascii_lowercase(), port)
        };
        if host.is_empty() {
            return None;
        }
        let port = match port {
            Some(port) => Some(port.parse::<u16>().ok()?),
            None => None,
        };
        let tail = &rest[end..];
        let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
        let path = tail[..path_end].trim_end_matches('/');
        if path.chars().any(|c| c.is_control() || c == ' ') {
            return None;
        }
        Some(Self {
            scheme,
            host,
            port,
            path: path.to_owned(),
        })
    }

    /// `scheme://host[:port]/path`, the request base and the display form.
    pub fn as_string(&self) -> String {
        match self.port {
            Some(port) => format!("{}://{}:{port}{}", self.scheme, self.host, self.path),
            None => format!("{}://{}{}", self.scheme, self.host, self.path),
        }
    }

    pub fn is_first_party(&self) -> bool {
        self.scheme == "https"
            && self.host == "api.anthropic.com"
            && self.port.is_none_or(|port| port == 443)
    }

    pub fn is_loopback(&self) -> bool {
        let bare = self.host.trim_start_matches('[').trim_end_matches(']');
        bare == "localhost"
            || bare.ends_with(".localhost")
            || bare
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    }
}

/// Who pays for the requests (EP §4.2.4 step 7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Billing {
    Metered,
    Unknown,
}

/// A custom header; the value is a secret.
#[derive(Debug)]
pub struct CustomHeader {
    /// Lower case.
    pub name: String,
    pub value: Secret,
}

/// The transport variables, merged like the credentials. Values are secrets:
/// a proxy URL can carry a password.
#[derive(Debug, Default)]
pub struct TransportEnv {
    pub values: Vec<(&'static str, Secret, EnvSource)>,
}

impl TransportEnv {
    pub fn get(&self, name: &str) -> Option<&Secret> {
        self.values
            .iter()
            .find(|(variable, _, _)| *variable == name)
            .map(|(_, value, _)| value)
    }
}

/// A usable Claude endpoint.
#[derive(Debug)]
pub struct ClaudeEndpoint {
    pub base_url: BaseUrl,
    pub base_url_origin: Option<Origin>,
    pub auth: AuthPlan,
    pub headers: Vec<CustomHeader>,
    pub betas: Vec<String>,
    pub transport: TransportEnv,
    pub billing: Billing,
}

impl ClaudeEndpoint {
    /// Provenance lines, labels only (EP §4.1.3).
    pub fn provenance(&self) -> Vec<String> {
        let mut lines = vec![match &self.base_url_origin {
            Some(origin) => format!(
                "endpoint: {} ({})",
                self.base_url.as_string(),
                origin.label()
            ),
            None => format!("endpoint: {} (default)", self.base_url.as_string()),
        }];
        for (slot, header) in [
            (&self.auth.bearer, "Authorization: Bearer"),
            (&self.auth.api_key, "x-api-key"),
        ] {
            if let Some(credential) = slot {
                lines.push(format!(
                    "credential: {} -> {header}",
                    credential.origin.label()
                ));
            }
        }
        if !self.headers.is_empty() {
            let names: Vec<_> = self
                .headers
                .iter()
                .map(|header| header.name.as_str())
                .collect();
            lines.push(format!("headers: {}", names.join(", ")));
        }
        lines
    }
}

/// Why there is no endpoint.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Reason {
    pub code: &'static str,
    /// The rendered guidance (EP §4.5).
    pub text: String,
}

#[derive(Debug)]
pub enum Verdict {
    Ready(Box<ClaudeEndpoint>),
    Unsupported(Reason),
    NotConfigured(Reason),
    Refused(Reason),
}

impl Verdict {
    /// The reason code; `None` when ready.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::Ready(_) => None,
            Self::Unsupported(reason) | Self::NotConfigured(reason) | Self::Refused(reason) => {
                Some(reason.code)
            }
        }
    }

    pub fn reason(&self) -> Option<&Reason> {
        match self {
            Self::Ready(_) => None,
            Self::Unsupported(reason) | Self::NotConfigured(reason) | Self::Refused(reason) => {
                Some(reason)
            }
        }
    }
}

/// A resolution: the verdict and the notices it produced.
#[derive(Debug)]
pub struct ClaudeCredentials {
    pub verdict: Verdict,
    pub notices: Vec<Notice>,
    /// The [`CREDENTIAL_ENV_NAMES`] whose effective value comes from the env
    /// block of user settings, set or removed there, whatever the verdict,
    /// and [`HELPER_ORIGIN`] (`apiKeyHelper`) when a ready verdict's slot
    /// comes from the helper of user settings: Claude Code runs it only
    /// with user setting sources. Names only.
    pub user_settings: Vec<&'static str>,
    /// An Anthropic profile on disk (an `active_config` file or the
    /// default profile, without `ANTHROPIC_PROFILE` or federation), held
    /// back while the verdict is `claude.no_usable_credential`: Claude Code
    /// uses its claude.ai login ahead of such a profile (EP §4.2.4 step 3),
    /// so the profile counts only once `claude auth status` names no such
    /// login ([`Self::refine`]) or Claude Code isn't installed
    /// ([`Self::without_claude_cli`]).
    pub profile: Option<Box<DeferredProfile>>,
}

/// What an Anthropic profile on disk would give, while
/// [`ClaudeCredentials::profile`] holds it back: the verdict (an `ant`
/// token or why there is none) and the notices that came with it.
#[derive(Debug)]
pub struct DeferredProfile {
    verdict: Verdict,
    notices: Vec<Notice>,
    label: String,
}

impl DeferredProfile {
    /// How the profile was found: `the active profile in
    /// ~/.config/anthropic`.
    pub fn label(&self) -> &str {
        &self.label
    }
}

impl ClaudeCredentials {
    /// The kind the transport rule reads.
    pub fn login_kind(&self) -> LoginKind {
        LoginKind::from_code(self.verdict.code())
    }

    /// The first of [`Self::user_settings`], which the transport rule reads:
    /// a Claude-session transport loads user settings for it (CT §3.1), so
    /// that Claude Code finds the same credential, helper, endpoint and
    /// transport values as the user's `claude`.
    pub fn session_user_settings(&self) -> Option<&'static str> {
        self.user_settings.first().copied()
    }

    /// Whether a profile on disk waits for Claude Code's answer.
    pub fn profile_pending(&self) -> bool {
        self.profile.is_some()
    }

    /// Refines `claude.no_usable_credential` with a check's answer (EP
    /// §4.2.4 step 3): `claude.subscription`, `claude.keychain_key` or
    /// `claude.none`. With a profile on disk, an answer that names neither a
    /// claude.ai login nor a key Claude Code keeps gives the profile's own
    /// verdict instead. Every other verdict, and an answer that names
    /// nothing, is kept. `config_dir` is the label of Claude Code's config
    /// dir.
    pub fn refine(mut self, status: &AuthStatus, config_dir: &str) -> Self {
        if self.verdict.code() != Some(guidance::CLAUDE_NO_USABLE_CREDENTIAL.code) {
            return self;
        }
        let profile = self.profile.take();
        self.verdict = match (status.login(), profile) {
            (LoginState::Subscription, _) => {
                Verdict::Unsupported(reason(guidance::CLAUDE_SUBSCRIPTION, &[]))
            }
            (LoginState::KeychainKey, _) => Verdict::Unsupported(reason(
                guidance::CLAUDE_KEYCHAIN_KEY,
                &[("config dir", config_dir)],
            )),
            (LoginState::SignedOut | LoginState::Other, Some(profile)) => {
                return self.with_profile(*profile);
            }
            (LoginState::SignedOut, None) => {
                Verdict::NotConfigured(reason(guidance::CLAUDE_NONE, &[]))
            }
            (LoginState::Other, None) => return self,
        };
        self
    }

    /// Claude Code is not on `PATH`, so no claude.ai login can take a
    /// profile's place: a profile on disk gives its own verdict.
    pub fn without_claude_cli(mut self) -> Self {
        match self.profile.take() {
            Some(profile) => self.with_profile(*profile),
            None => self,
        }
    }

    /// `claude auth status` gave no answer (`detail`, scrubbed), so Quip
    /// can't tell whether Claude Code uses a profile on disk or its
    /// claude.ai login: `Unsupported(claude.profile_unconfirmed)`. Without
    /// a profile on disk nothing changes.
    pub fn unconfirmed(mut self, detail: &str) -> Self {
        if let Some(profile) = self.profile.take() {
            self.verdict = Verdict::Unsupported(reason(
                guidance::CLAUDE_PROFILE_UNCONFIRMED,
                &[("source", &profile.label), ("detail", detail)],
            ));
        }
        self
    }

    /// Settles a profile on disk with a `claude auth status --json` run's
    /// outcome (EP §4.2.4 step 3): an answer [refines](Self::refine), a
    /// `claude` not on `PATH` gives the profile's verdict
    /// ([`Self::without_claude_cli`]), and any other failure gives
    /// `claude.profile_unconfirmed` ([`Self::unconfirmed`]). Without a
    /// profile on disk nothing changes. `config_dir` is the label of Claude
    /// Code's config dir.
    pub fn settle_profile(
        self,
        outcome: &Result<AuthStatus, AuthStatusError>,
        config_dir: &str,
    ) -> Self {
        if !self.profile_pending() {
            return self;
        }
        match outcome {
            Ok(status) => self.refine(status, config_dir),
            Err(AuthStatusError::Spawn(crate::SpawnError::NotFound)) => self.without_claude_cli(),
            Err(error) => self.unconfirmed(&error.to_string()),
        }
    }

    fn with_profile(mut self, profile: DeferredProfile) -> Self {
        self.verdict = profile.verdict;
        self.notices.extend(profile.notices);
        self
    }
}

/// The provider switches, in Claude Code's order.
const CLOUD_SWITCHES: [(&str, &str); 4] = [
    ("CLAUDE_CODE_USE_BEDROCK", "Bedrock"),
    ("CLAUDE_CODE_USE_VERTEX", "Vertex"),
    ("CLAUDE_CODE_USE_FOUNDRY", "Foundry"),
    ("CLAUDE_CODE_USE_ANTHROPIC_AWS", "Claude Platform on AWS"),
];

/// Resolves Claude credentials. Reads no file but an Anthropic profile's
/// marker and settings (never its credentials), looks for `ant` on `PATH`
/// only for a profile, and runs nothing: a helper or `ant` runs when a
/// request needs its value.
pub fn resolve(config: &ClaudeConfig, snapshot: &EnvView, fs: &dyn Fs) -> ClaudeCredentials {
    let mut notices = Vec::new();
    let mut on_disk = None;
    let verdict = verdict(config, snapshot, fs, &mut notices, &mut on_disk);
    let (verdict, profile) = match on_disk {
        Some(OnDisk {
            notices_from,
            label,
        }) => (
            Verdict::NotConfigured(reason(guidance::CLAUDE_NO_USABLE_CREDENTIAL, &[])),
            Some(Box::new(DeferredProfile {
                verdict,
                notices: notices.split_off(notices_from),
                label,
            })),
        ),
        None => (verdict, None),
    };
    let mut user_settings = user_settings_names(config, snapshot);
    if let Verdict::Ready(endpoint) = &verdict
        && endpoint.auth.user_helper()
    {
        // After the credential variables, which name the slots the helper
        // leaves alone, and before the endpoint and transport ones.
        let at = user_settings
            .iter()
            .take_while(|name| SLOT_ENV_NAMES.contains(name))
            .count();
        user_settings.insert(at, HELPER_ORIGIN);
    }
    ClaudeCredentials {
        verdict,
        notices,
        user_settings,
        profile,
    }
}

/// The credential variables, ahead of `apiKeyHelper` in
/// [`ClaudeCredentials::user_settings`].
const SLOT_ENV_NAMES: [&str; 3] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

/// Where [`verdict`] chose a profile on disk: everything it decides from
/// there on, the notices included, is that profile's.
struct OnDisk {
    notices_from: usize,
    label: String,
}

/// The credential, endpoint and transport names the user layer sets or
/// removes and the merge keeps: not overridden by the managed layer, which
/// Claude Code loads whatever its setting sources, and not ignored under
/// `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST`.
fn user_settings_names(config: &ClaudeConfig, snapshot: &EnvView) -> Vec<&'static str> {
    let Some(user) = &config.secrets.user else {
        return Vec::new();
    };
    let host_managed = managed_by_host(snapshot);
    CREDENTIAL_ENV_NAMES
        .iter()
        .copied()
        .filter(|name| {
            user.values.contains_key(name)
                && !(host_managed && IGNORED_WHEN_MANAGED_BY_HOST.contains(name))
                && config
                    .secrets
                    .managed
                    .as_ref()
                    .is_none_or(|managed| !managed.values.contains_key(name))
        })
        .collect()
}

fn verdict(
    config: &ClaudeConfig,
    snapshot: &EnvView,
    fs: &dyn Fs,
    notices: &mut Vec<Notice>,
    on_disk: &mut Option<OnDisk>,
) -> Verdict {
    if let Some((variable, provider)) = CLOUD_SWITCHES
        .iter()
        .find(|(variable, _)| config.env.is_truthy(variable))
    {
        return Verdict::Unsupported(reason(
            guidance::CLAUDE_CLOUD_PROVIDER,
            &[("Bedrock/Vertex/Foundry", provider), ("variable", variable)],
        ));
    }
    let mut env = CredentialEnv::merge(snapshot, &config.secrets);
    let command_env = command_env(snapshot, &env, &config.env);
    let bearer = env.take("ANTHROPIC_AUTH_TOKEN");
    let api_key = env.take("ANTHROPIC_API_KEY");
    for (secret, origin) in bearer.iter().chain(api_key.iter()) {
        if is_oauth_shaped(secret.value()) {
            return Verdict::Refused(reason(
                guidance::CLAUDE_OAUTH_SHAPED_TOKEN,
                &[("source", &origin.label())],
            ));
        }
    }
    let mut bearer = bearer.map(|(secret, origin)| Credential::fixed(secret, origin));
    let mut api_key = api_key.map(|(secret, origin)| Credential::fixed(secret, origin));
    if bearer.is_none() || api_key.is_none() {
        match helper_command(config, snapshot, &command_env) {
            Ok(Some((command, origin))) => {
                for slot in [&mut bearer, &mut api_key] {
                    if slot.is_none() {
                        *slot = Some(Credential {
                            value: CredentialValue::Command(command.clone()),
                            origin,
                        });
                    }
                }
            }
            Ok(None) => {}
            Err(verdict) => return verdict,
        }
    }
    let mut profile = None;
    if bearer.is_none() && api_key.is_none() {
        if env.get("CLAUDE_CODE_OAUTH_TOKEN").is_some() {
            return Verdict::Unsupported(reason(guidance::CLAUDE_SETUP_TOKEN, &[]));
        }
        let found = match profile_source(&env, snapshot, fs) {
            Ok(Some(found)) => found,
            Ok(None) => {
                return Verdict::NotConfigured(reason(guidance::CLAUDE_NO_USABLE_CREDENTIAL, &[]));
            }
            Err(verdict) => return verdict,
        };
        if !found.explicit {
            *on_disk = Some(OnDisk {
                notices_from: notices.len(),
                label: found.label.clone(),
            });
        }
        if found.unusable_name {
            return Verdict::Unsupported(reason(
                guidance::CLAUDE_PROFILE_UNREADABLE,
                &[
                    ("file", &found.label),
                    ("problem", "`ant` doesn't accept that profile name"),
                ],
            ));
        }
        bearer = match ant_command(config, snapshot, &command_env, fs) {
            Ok(command) => Some(Credential {
                value: CredentialValue::Command(command),
                origin: Origin {
                    variable: ANT_ORIGIN,
                    source: found.source,
                },
            }),
            Err(AntRefusal::Missing) => {
                return Verdict::NotConfigured(reason(
                    guidance::CLAUDE_ANT_MISSING,
                    &[("source", &found.label)],
                ));
            }
            Err(AntRefusal::NoHome) => {
                return Verdict::NotConfigured(reason(
                    guidance::CLAUDE_COMMAND_NO_HOME,
                    &[("source", command::ANT_LABEL)],
                ));
            }
        };
        profile = Some(found);
    }
    // A profile's own base_url, read only when no ANTHROPIC_BASE_URL
    // overrides it, as in the SDKs and `ant` (EP §4.4).
    let profile_base = match (&profile, env.get("ANTHROPIC_BASE_URL")) {
        (Some(profile), None) => match profile.base_url(fs, snapshot) {
            Ok(base) => base,
            Err(verdict) => return verdict,
        },
        _ => None,
    };
    let (base_url, base_url_origin) = match (env.get("ANTHROPIC_BASE_URL"), profile_base) {
        (Some((value, origin)), _) => match BaseUrl::parse(value.value()) {
            Some(url) => (url, Some(origin)),
            None => {
                return Verdict::Unsupported(reason(
                    guidance::CLAUDE_BASE_URL_INVALID,
                    &[("source", origin.source.label())],
                ));
            }
        },
        (None, Some((url, origin))) => (url, Some(origin)),
        (None, None) => (
            BaseUrl::parse(DEFAULT_BASE_URL).expect("the default URL parses"),
            None,
        ),
    };
    if base_url.scheme == "http" && !base_url.is_loopback() {
        notices.push(Notice {
            code: guidance::CLAUDE_PLAIN_HTTP.code,
            text: guidance::CLAUDE_PLAIN_HTTP.render(&[("host", &base_url.host)]),
        });
    }
    let headers = match env.get("ANTHROPIC_CUSTOM_HEADERS") {
        Some((value, origin)) => {
            let headers = custom_headers(value.value(), notices);
            if let Some(header) = headers
                .iter()
                .find(|header| is_oauth_shaped(header.value.value()))
            {
                let source = format!("the {} header of {}", header.name, origin.label());
                return Verdict::Refused(reason(
                    guidance::CLAUDE_OAUTH_SHAPED_TOKEN,
                    &[("source", &source)],
                ));
            }
            headers
        }
        None => Vec::new(),
    };
    let betas = env
        .get("ANTHROPIC_BETAS")
        .map(|(value, _)| {
            value
                .value()
                .split(',')
                .map(str::trim)
                .filter(|beta| !beta.is_empty() && plain_label(beta) == *beta)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut transport = TransportEnv::default();
    for &name in TRANSPORT_ENV_NAMES {
        if let Some((value, origin)) = env.take(name) {
            transport.values.push((name, value, origin.source));
        }
    }
    let billing = if base_url.is_first_party() {
        Billing::Metered
    } else {
        Billing::Unknown
    };
    Verdict::Ready(Box::new(ClaudeEndpoint {
        base_url,
        base_url_origin,
        auth: AuthPlan { bearer, api_key },
        headers,
        betas,
        transport,
        billing,
    }))
}

fn reason(guidance: guidance::Guidance, substitutions: &[(&str, &str)]) -> Reason {
    Reason {
        code: guidance.code,
        text: guidance.render(substitutions),
    }
}

/// The environment a credential command gets, as Claude Code's would be:
/// the snapshot with the credential, endpoint and transport variables and
/// the allowlisted variables the settings layers set or remove applied.
/// Other names in a settings `env` block are not read, so a command doesn't
/// see them (EP §4.7).
fn command_env(
    snapshot: &EnvView,
    merged: &CredentialEnv,
    effective: &super::env::ClaudeEnv,
) -> EnvView {
    let mut env = snapshot.clone();
    for &name in CREDENTIAL_ENV_NAMES {
        env = match merged.get(name) {
            Some((value, origin)) if origin.source != EnvSource::Shell => {
                env.with(name, value.value())
            }
            Some(_) => env,
            None => env.without(name),
        };
    }
    for (name, value) in effective.iter() {
        if value.source != EnvSource::Shell {
            env = env.with(name, &value.value);
        }
    }
    env
}

/// The `apiKeyHelper` of the highest user or managed layer that sets one,
/// as a command and the origin of the slots it fills. `Ok(None)` without
/// a helper, or with an empty one, which Claude Code ignores; a verdict
/// when the helper can't run.
fn helper_command(
    config: &ClaudeConfig,
    snapshot: &EnvView,
    command_env: &EnvView,
) -> Result<Option<(CommandCredential, Origin)>, Verdict> {
    let Some(layer) = config.settings.api_key_helper(config.env.managed_by_host()) else {
        return Ok(None);
    };
    let secrets = match layer {
        ClaudeLayerKind::User => config.secrets.user.as_ref(),
        ClaudeLayerKind::Managed => config.secrets.managed.as_ref(),
    };
    let Some(helper) = secrets
        .and_then(SecretEnv::helper)
        .filter(|helper| !helper.value().trim().is_empty())
    else {
        return Ok(None);
    };
    let file = config
        .settings
        .layers()
        .find(|candidate| candidate.kind == layer)
        .map(|candidate| format!("{} ({})", layer.label(), candidate.file))
        .unwrap_or_else(|| layer.label().to_owned());
    let ttl = command::helper_ttl(config.env.value(command::HELPER_TTL_VARIABLE));
    let scrubber = config.scrubber(snapshot);
    match CommandSpec::claude_helper(helper, layer.label(), command_env, ttl, &scrubber) {
        Ok(spec) => Ok(Some((
            CommandCredential::standalone(spec),
            Origin {
                variable: HELPER_ORIGIN,
                source: layer.into(),
            },
        ))),
        Err(HelperRefusal::Relative) => Err(Verdict::Unsupported(reason(
            guidance::CLAUDE_HELPER_RELATIVE,
            &[("layer", &file)],
        ))),
        Err(HelperRefusal::NoHome) => Err(Verdict::NotConfigured(reason(
            guidance::CLAUDE_COMMAND_NO_HOME,
            &[("source", &format!("apiKeyHelper in {file}"))],
        ))),
    }
}

/// Why the `ant` token can't be had.
enum AntRefusal {
    /// `ant` is not on the sanitized `PATH`.
    Missing,
    NoHome,
}

/// `ant auth print-credentials --access-token`, when `ant` is a file on
/// the `PATH` the command gets (its absolute entries).
fn ant_command(
    config: &ClaudeConfig,
    snapshot: &EnvView,
    command_env: &EnvView,
    fs: &dyn Fs,
) -> Result<CommandCredential, AntRefusal> {
    let path = command::sanitized_path(command_env.get_os("PATH").unwrap_or_default());
    let found = std::env::split_paths(&path).any(|dir| {
        fs.kind(&dir.join("ant"))
            .is_ok_and(|kind| kind == FileKind::File)
    });
    if !found {
        return Err(AntRefusal::Missing);
    }
    let scrubber = config.scrubber(snapshot);
    CommandSpec::ant(command_env, &scrubber)
        .map(CommandCredential::standalone)
        .ok_or(AntRefusal::NoHome)
}

/// The variables workload identity federation needs besides
/// `ANTHROPIC_FEDERATION_RULE_ID`: the SDKs use federation only when all of
/// them are set.
const FEDERATION_NEEDS: [&[&str]; 2] = [
    &["ANTHROPIC_ORGANIZATION_ID"],
    &["ANTHROPIC_IDENTITY_TOKEN_FILE", "ANTHROPIC_IDENTITY_TOKEN"],
];

/// The most of `active_config` or a profile's settings file that is read.
const MAX_PROFILE_FILE_BYTES: u64 = 64 * 1024;

/// An Anthropic profile `ant` would print the token of.
struct Profile {
    /// How it was chosen, for guidance: `ANTHROPIC_PROFILE from the
    /// environment`, or `the active profile in ~/.config/anthropic`.
    label: String,
    /// The `ant` token's [`Origin::source`].
    source: EnvSource,
    /// The profile's name and the folder `ant` keeps it in, when it has one
    /// (federation without `ANTHROPIC_PROFILE` has none).
    config: Option<(String, std::path::PathBuf)>,
    /// A name `ant` and the SDKs refuse: empty, `.`, `..`, or with a
    /// character other than a letter, digit, `_`, `.` or `-`.
    unusable_name: bool,
    /// Chosen by `ANTHROPIC_PROFILE` or federation, which Claude Code puts
    /// ahead of its claude.ai login; a profile on disk comes after it.
    explicit: bool,
}

impl Profile {
    /// The `base_url` in `configs/<name>.json`, when the profile sets one.
    /// The file holds settings, never tokens (those are in `credentials/`,
    /// which Quip never opens). A file Quip can't read, or whose
    /// `base_url` is not an http or https URL, is
    /// `Unsupported(claude.profile_unreadable)`: the profile's requests
    /// might go elsewhere than Quip would send them.
    fn base_url(
        &self,
        fs: &dyn Fs,
        snapshot: &EnvView,
    ) -> Result<Option<(BaseUrl, Origin)>, Verdict> {
        let Some((name, dir)) = &self.config else {
            return Ok(None);
        };
        let file = dir.join("configs").join(format!("{name}.json"));
        let unreadable = |problem: &str| {
            Verdict::Unsupported(reason(
                guidance::CLAUDE_PROFILE_UNREADABLE,
                &[
                    ("file", crate::label(&file, snapshot).as_str()),
                    ("problem", problem),
                ],
            ))
        };
        let bytes = match fs.read(&file, MAX_PROFILE_FILE_BYTES) {
            Ok(bytes) => bytes,
            // `ant` reports a profile without settings itself.
            Err(crate::io::ReadError::NotFound) => return Ok(None),
            Err(crate::io::ReadError::TooLarge) => return Err(unreadable("it is too large")),
            Err(_) => return Err(unreadable("it can't be read")),
        };
        #[derive(serde::Deserialize)]
        struct Settings {
            #[serde(default)]
            base_url: Option<serde_json::Value>,
        }
        // The parse error can quote the file, so it is never shown.
        let Ok(settings) = serde_json::from_slice::<Settings>(&bytes) else {
            return Err(unreadable("it is not a JSON object"));
        };
        let value = match settings.base_url {
            None | Some(serde_json::Value::Null) => return Ok(None),
            Some(serde_json::Value::String(value)) => value,
            Some(_) => return Err(unreadable("its base_url is not a string")),
        };
        let value = zeroize::Zeroizing::new(value);
        if value.trim().is_empty() {
            return Ok(None);
        }
        let url = BaseUrl::parse(&value)
            .ok_or_else(|| unreadable("its base_url is not an http or https URL"))?;
        Ok(Some((
            url,
            Origin {
                variable: PROFILE_BASE_URL_ORIGIN,
                source: self.source,
            },
        )))
    }
}

/// Whether `ant` and the SDKs accept a profile name: letters, digits, `_`,
/// `.` and `-`, but not `.` or `..` (the SDKs' `validateProfileName`).
fn plain_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// The folder `ant` keeps its profiles in: `ANTHROPIC_CONFIG_DIR` when it is
/// absolute, else `$XDG_CONFIG_HOME/anthropic`, else `~/.config/anthropic`.
fn profile_dir(env: &CredentialEnv, snapshot: &EnvView) -> Option<std::path::PathBuf> {
    if let Some((value, _)) = env.get("ANTHROPIC_CONFIG_DIR") {
        let dir = std::path::PathBuf::from(value.value());
        if dir.is_absolute() {
            return Some(dir);
        }
    }
    snapshot
        .non_empty("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home_dir(snapshot).map(|home| home.join(".config")))
        .map(|base| base.join("anthropic"))
}

/// `ANTHROPIC_PROFILE`, complete workload identity federation, or the
/// profile on disk in [`profile_dir`], in `ant`'s order. A federation rule
/// without the rest of its set is
/// `NotConfigured(claude.federation_incomplete)`: the SDKs would skip it, and
/// `ant` would print the token of whatever profile is active.
///
/// The profile on disk is the one `active_config` names (trimmed; empty
/// names `default`), else `default`, as in the SDKs, and it counts only when
/// its `configs/<name>.json` exists: without that file the SDKs find no
/// profile.
fn profile_source(
    env: &CredentialEnv,
    snapshot: &EnvView,
    fs: &dyn Fs,
) -> Result<Option<Profile>, Verdict> {
    let dir = profile_dir(env, snapshot);
    let named = |name: &str, label: String, source: EnvSource, explicit: bool| {
        let unusable_name = !plain_profile_name(name);
        Profile {
            label,
            source,
            config: dir
                .clone()
                .filter(|_| !unusable_name)
                .map(|dir| (name.to_owned(), dir)),
            unusable_name,
            explicit,
        }
    };
    if let Some((value, origin)) = env.get("ANTHROPIC_PROFILE") {
        return Ok(Some(named(
            value.value().trim(),
            origin.label(),
            origin.source,
            true,
        )));
    }
    if let Some((_, origin)) = env.get("ANTHROPIC_FEDERATION_RULE_ID") {
        let missing: Vec<String> = FEDERATION_NEEDS
            .iter()
            .filter(|names| names.iter().all(|name| env.get(name).is_none()))
            .map(|names| names.join(" or "))
            .collect();
        if !missing.is_empty() {
            return Err(Verdict::NotConfigured(reason(
                guidance::CLAUDE_FEDERATION_INCOMPLETE,
                &[
                    ("source", &origin.label()),
                    ("missing", &missing.join(" and ")),
                ],
            )));
        }
        return Ok(Some(Profile {
            label: origin.label(),
            source: origin.source,
            config: None,
            unusable_name: false,
            explicit: true,
        }));
    }
    let Some(dir) = dir.clone() else {
        return Ok(None);
    };
    let marker = dir.join("active_config");
    let (name, label) = if fs.kind(&marker).is_ok_and(|kind| kind == FileKind::File) {
        let name = fs
            .read(&marker, MAX_PROFILE_FILE_BYTES)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .unwrap_or_default();
        let name = match name.trim() {
            "" => "default".to_owned(),
            name => name.to_owned(),
        };
        let label = format!("the active profile in {}", crate::label(&dir, snapshot));
        (name, label)
    } else {
        let label = format!("the default profile in {}", crate::label(&dir, snapshot));
        ("default".to_owned(), label)
    };
    let profile = named(&name, label, EnvSource::Shell, false);
    let exists = match &profile.config {
        Some((name, dir)) => fs
            .kind(&dir.join("configs").join(format!("{name}.json")))
            .is_ok_and(|kind| kind == FileKind::File),
        // A name the SDKs refuse is still the profile `ant` would try.
        None => true,
    };
    Ok(exists.then_some(profile))
}

/// Parses `Name: value` lines. Credential and framing headers, malformed
/// lines and values with CR or NUL are refused with a notice naming the
/// header (or the line number), never the value.
fn custom_headers(text: &str, notices: &mut Vec<Notice>) -> Vec<CustomHeader> {
    let mut headers = Vec::new();
    for (index, line) in text.split('\n').enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let parsed = line.split_once(':').and_then(|(name, value)| {
            let name = name.trim();
            let value = value.trim_start_matches([' ', '\t']);
            let token = !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
            (token && !value.contains(['\r', '\0'])).then_some((name, value))
        });
        let Some((name, value)) = parsed else {
            notices.push(Notice {
                code: guidance::CLAUDE_HEADER_INVALID.code,
                text: guidance::CLAUDE_HEADER_INVALID.render(&[("line", &(index + 1).to_string())]),
            });
            continue;
        };
        let name = name.to_ascii_lowercase();
        if REFUSED_HEADERS.contains(&name.as_str()) {
            notices.push(Notice {
                code: guidance::CLAUDE_HEADER_REFUSED.code,
                text: guidance::CLAUDE_HEADER_REFUSED.render(&[("name", &name)]),
            });
            continue;
        }
        headers.retain(|header: &CustomHeader| header.name != name);
        headers.push(CustomHeader {
            name,
            value: Secret::new(value.trim_end_matches([' ', '\t'])),
        });
    }
    headers
}
