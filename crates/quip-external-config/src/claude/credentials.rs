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
//! 4. `apiKeyHelper` for a slot the environment leaves empty:
//!    `Unsupported(claude.helper_not_yet)` until slice 3;
//! 5. with neither slot: `CLAUDE_CODE_OAUTH_TOKEN` gives
//!    `Unsupported(claude.setup_token)`, an Anthropic profile
//!    `Unsupported(claude.profile_not_yet)`, anything else
//!    `NotConfigured(claude.no_usable_credential)`;
//! 6. the base URL, custom headers, betas, transport variables and billing.
//!
//! An explicit check (`claude auth status --json`) can then refine
//! `claude.no_usable_credential` with [`ClaudeCredentials::refine`], and
//! [`ClaudeCredentials::login_kind`] feeds the transport rule.
//!
//! Nothing here implements `Serialize` or `Clone`; values leave only through
//! [`Secret::expose`].

use super::auth_status::{AuthStatus, LoginState};
use super::env::{ClaudeEnv, EnvSource, IGNORED_WHEN_MANAGED_BY_HOST, effective, managed_by_host};
use super::settings::{ClaudeLayerKind, ClaudeSettings, plain_label};
use super::transport::LoginKind;
use crate::{EnvView, FileKind, Fs, Notice, Platform, Secret, guidance, home_dir, scrub::Scrubber};
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use std::{collections::BTreeMap, fmt, path::Path};

/// Credential, endpoint and transport names read under the feature.
pub const CREDENTIAL_ENV_NAMES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_BETAS",
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_FEDERATION_RULE_ID",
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

/// One layer's credential `env` entries.
#[derive(Default)]
pub struct SecretEnv {
    values: BTreeMap<&'static str, Secret>,
}

impl SecretEnv {
    pub(crate) fn insert(&mut self, name: &'static str, value: Secret) {
        self.values.insert(name, value);
    }

    pub(crate) fn remove(&mut self, name: &str) {
        self.values.remove(name);
    }

    pub(crate) fn clear(&mut self) {
        self.values.clear();
    }

    pub fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.values.keys().copied()
    }
}

impl fmt::Debug for SecretEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.values.keys()).finish()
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

/// Reads a JSON value into a secret: strings as they are, numbers and
/// booleans as text. `None` for null, arrays and objects.
pub(crate) struct SecretSeed;

impl<'de> DeserializeSeed<'de> for SecretSeed {
    type Value = Option<Secret>;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for SecretSeed {
    type Value = Option<Secret>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string")
    }
    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Some(Secret::new(value)))
    }
    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        Ok(Some(Secret::from_string(value)))
    }
    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Some(Secret::new(if value { "true" } else { "false" })))
    }
    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Some(Secret::from_string(value.to_string())))
    }
    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Some(Secret::from_string(value.to_string())))
    }
    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
        Ok(Some(Secret::from_string(value.to_string())))
    }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

/// Where a credential or endpoint value came from: a variable name and a
/// source, never the value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Origin {
    pub variable: &'static str,
    pub source: EnvSource,
}

impl Origin {
    /// `ANTHROPIC_AUTH_TOKEN from the env block of user settings`.
    pub fn label(&self) -> String {
        format!("{} from {}", self.variable, self.source.label())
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
}

/// One filled header slot.
#[derive(Debug)]
pub struct Credential {
    pub secret: Secret,
    pub origin: Origin,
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
    /// The first filled slot that came from the env block of user settings,
    /// for [`crate::guidance::CLAUDE_SESSION_USER_SETTINGS`].
    pub fn user_settings_credential(&self) -> Option<&'static str> {
        [&self.auth.bearer, &self.auth.api_key]
            .into_iter()
            .flatten()
            .find(|credential| credential.origin.source == EnvSource::UserSettings)
            .map(|credential| credential.origin.variable)
    }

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
}

impl ClaudeCredentials {
    /// The kind the transport rule reads.
    pub fn login_kind(&self) -> LoginKind {
        LoginKind::from_code(self.verdict.code())
    }

    /// Refines `claude.no_usable_credential` with an explicit check's answer
    /// (EP §4.2.4 step 3): `claude.subscription`, `claude.keychain_key` or
    /// `claude.none`. Every other verdict, and an answer that names none of
    /// those, is kept. `config_dir` is the label of Claude Code's config dir.
    pub fn refine(mut self, status: &AuthStatus, config_dir: &str) -> Self {
        if self.verdict.code() != Some(guidance::CLAUDE_NO_USABLE_CREDENTIAL.code) {
            return self;
        }
        self.verdict = match status.login() {
            LoginState::Subscription => {
                Verdict::Unsupported(reason(guidance::CLAUDE_SUBSCRIPTION, &[]))
            }
            LoginState::KeychainKey => Verdict::Unsupported(reason(
                guidance::CLAUDE_KEYCHAIN_KEY,
                &[("config dir", config_dir)],
            )),
            LoginState::SignedOut => Verdict::NotConfigured(reason(guidance::CLAUDE_NONE, &[])),
            LoginState::Other => return self,
        };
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

/// Resolves Claude credentials. Reads no file except the Anthropic profile
/// marker, and runs nothing.
pub fn resolve(config: &ClaudeConfig, snapshot: &EnvView, fs: &dyn Fs) -> ClaudeCredentials {
    let mut notices = Vec::new();
    let verdict = verdict(config, snapshot, fs, &mut notices);
    ClaudeCredentials { verdict, notices }
}

fn verdict(
    config: &ClaudeConfig,
    snapshot: &EnvView,
    fs: &dyn Fs,
    notices: &mut Vec<Notice>,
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
    let helper = config.settings.api_key_helper(config.env.managed_by_host());
    if let Some(layer) = helper
        && (bearer.is_none() || api_key.is_none())
    {
        let file = config
            .settings
            .layers()
            .find(|candidate| candidate.kind == layer)
            .map(|candidate| format!("{} ({})", layer.label(), candidate.file))
            .unwrap_or_else(|| layer.label().to_owned());
        return Verdict::Unsupported(reason(guidance::CLAUDE_HELPER_NOT_YET, &[("layer", &file)]));
    }
    if bearer.is_none() && api_key.is_none() {
        if env.get("CLAUDE_CODE_OAUTH_TOKEN").is_some() {
            return Verdict::Unsupported(reason(guidance::CLAUDE_SETUP_TOKEN, &[]));
        }
        if let Some(source) = profile_source(&env, snapshot, fs) {
            return Verdict::Unsupported(reason(
                guidance::CLAUDE_PROFILE_NOT_YET,
                &[("source", &source)],
            ));
        }
        return Verdict::NotConfigured(reason(guidance::CLAUDE_NO_USABLE_CREDENTIAL, &[]));
    }
    let (base_url, base_url_origin) = match env.get("ANTHROPIC_BASE_URL") {
        Some((value, origin)) => match BaseUrl::parse(value.value()) {
            Some(url) => (url, Some(origin)),
            None => {
                return Verdict::Unsupported(reason(
                    guidance::CLAUDE_BASE_URL_INVALID,
                    &[("source", origin.source.label())],
                ));
            }
        },
        None => (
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
        auth: AuthPlan {
            bearer: bearer.map(|(secret, origin)| Credential { secret, origin }),
            api_key: api_key.map(|(secret, origin)| Credential { secret, origin }),
        },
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

/// `ANTHROPIC_PROFILE`, `ANTHROPIC_FEDERATION_RULE_ID`, or an active profile
/// under `$XDG_CONFIG_HOME/anthropic` (else `~/.config/anthropic`): a label
/// for the guidance.
fn profile_source(env: &CredentialEnv, snapshot: &EnvView, fs: &dyn Fs) -> Option<String> {
    for name in ["ANTHROPIC_PROFILE", "ANTHROPIC_FEDERATION_RULE_ID"] {
        if let Some((_, origin)) = env.get(name) {
            return Some(origin.label());
        }
    }
    let base = snapshot
        .non_empty("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home_dir(snapshot).map(|home| home.join(".config")))?;
    let marker = base.join("anthropic").join("active_config");
    fs.kind(&marker)
        .is_ok_and(|kind| kind == FileKind::File)
        .then(|| {
            format!(
                "the active profile in {}",
                crate::label(&base.join("anthropic"), snapshot)
            )
        })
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
