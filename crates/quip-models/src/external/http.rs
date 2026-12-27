//! The shared HTTP layer of the external providers (EP §5.1).
//!
//! An [`HttpPlan`] holds everything one endpoint needs: the destination, the
//! credential and custom headers as [`Secret`]s, the transport variables and
//! the destination guards. [`HttpClient`] builds one `reqwest::Client` from
//! it and sends every request through [`HttpClient::send`], which runs the
//! guards first, so no request path can skip them and a refused request
//! sends no byte.
//!
//! - **Guards** (EP §4.1.7). A Claude plan refuses a subscription-shaped
//!   token (`sk-ant-oat`) in any credential or custom header. A Responses
//!   plan refuses the ChatGPT backend (`chatgpt.com`, `chatgpt-staging.com`
//!   and their subdomains, `chat.openai.com` and the resolved
//!   `chatgpt_base_url`'s host) and a
//!   ChatGPT access token (a JWT carrying the `https://api.openai.com/auth`
//!   claim) in any header or query value.
//!
//! - **Transport.** Proxies (`https_proxy`, `http_proxy`, `all_proxy` and
//!   `no_proxy`, lower case winning over upper case as in curl and Node's
//!   undici; a proxy must be an `http` or `https` URL, as Claude Code
//!   requires, so a SOCKS proxy refuses the client instead of failing every
//!   connection) and extra roots (`SSL_CERT_FILE`, `SSL_CERT_DIR`,
//!   `NODE_EXTRA_CA_CERTS`, Codex's `CODEX_CA_CERTIFICATE`) and the client
//!   certificate
//!   (`CLAUDE_CODE_CLIENT_CERT` with `CLAUDE_CODE_CLIENT_KEY`) come only from
//!   the plan's transport variables, never from the daemon's environment.
//!   The built-in roots are the Mozilla set (`webpki-roots`), the store
//!   Node's bundled roots also come from. The connection speaks HTTP/1.1.
//! - **Timeouts.** Connect 30 s; each read of a streamed body 300 s; no
//!   total limit. Dropping a response closes its connection.
//! - **Credentials.** Credential headers are marked sensitive. A credential
//!   leaves its `Secret` only here, in one private function, on its way into
//!   a header, a [`Scrubber`] or the chat's redactor's opaque
//!   [`Credentials`] set ([`HttpPlan::redaction_credentials`]).
//! - **Credential commands** (EP §4.2.5, §4.3.4, §4.4). A slot a command
//!   fills ([`CredentialValue::Command`]) takes the command's current value
//!   before every request, off the async worker, so the cache's refresh
//!   interval, JWT expiry and single flight apply; the guards then run on
//!   that value, so a refreshed value is checked like a fixed one. A
//!   response whose status the command's kind re-runs on (401, and 403 for
//!   `apiKeyHelper`) marks the value rejected, and the request is sent
//!   once more with the command's new value. A command that fails gives
//!   [`ErrorKind::Authentication`] with its reason code and at most one
//!   scrubbed line of its standard error. A deadline on a whole exchange
//!   (the count, reachability and discovery calls) starts only once the
//!   commands have their values ([`HttpClient::exchange`]), so a slow
//!   command is never reported as a host that didn't answer.
//! - **Error bodies** are read up to 64 KiB. Messages built from them are
//!   scrubbed and cut to 500 characters, and provider codes to 64.
//! - **Response headers** are read only for `retry-after`, `x-should-retry`,
//!   the request id and the subscription signals of EP §4.1.7.

use super::egress;
use crate::{ErrorKind, ModelError, TransientCause, classify::retry_after_ms};
use bytes::Bytes;
pub use quip_external_config::codex::guards::{
    CHATGPT_AUTH_CLAIM, holds_chatgpt_token, is_chatgpt_host,
};
use quip_external_config::{
    Secret,
    claude::{
        credentials::{AuthPlan, BaseUrl, CustomHeader, OAUTH_TOKEN_PREFIX, Origin, TransportEnv},
        env::EnvSource,
    },
    codex::{
        credentials::{CodexEndpoint, is_openai_api_host},
        guards::normalize_host,
    },
    command::{self, CommandCredential, CredentialValue, Fresh},
    guidance,
    scrub::Scrubber,
};
use quip_secrets::Credentials;
use reqwest::{
    Certificate, Client, Identity, Method, NoProxy, Proxy, Response, StatusCode, Url,
    header::{HeaderMap, HeaderName, HeaderValue},
    redirect::Policy,
};
use sha2::{Digest, Sha256};
use std::{fmt, path::Path, sync::Arc, time::Duration};

/// How long a connection may take to open.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest wait for response headers or for the next read of a body.
pub const IDLE_READ_TIMEOUT: Duration = Duration::from_secs(300);
/// The most of an error body that is read.
pub const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// The longest provider message an error shows.
pub const MAX_ERROR_MESSAGE_CHARS: usize = 500;
/// The longest provider code an error shows.
pub use quip_types::MAX_PROVIDER_CODE_CHARS;
/// The largest CA bundle, certificate or key file read.
const MAX_PEM_BYTES: u64 = 4 * 1024 * 1024;
/// The most files read from `SSL_CERT_DIR`.
const MAX_CERT_DIR_FILES: usize = 1_024;

/// `quip/<version>`; Claude Code and Codex identity headers are never sent.
pub const USER_AGENT: &str = concat!("quip/", env!("CARGO_PKG_VERSION"));

/// The one place a credential value leaves its [`Secret`] (EP §10.2).
#[allow(clippy::disallowed_methods)]
fn reveal(secret: &Secret) -> &str {
    secret.expose()
}

/// The wire family an endpoint speaks, which also keys its seals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Family {
    Anthropic,
    OpenAiResponses,
}

impl Family {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiResponses => "openai_responses",
        }
    }
}

/// An endpoint's key (EP §5.4.1): the first 16 hex characters of
/// `sha256("quip-endpoint-v1\n" + family + "\n" + scheme://host:port/path)`,
/// with the port always written and no credential or query. It binds seals
/// and keys the per-endpoint memory.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct EndpointKey(String);

impl EndpointKey {
    pub fn new(family: Family, base: &BaseUrl) -> Self {
        let port = base
            .port
            .unwrap_or(if base.scheme == "https" { 443 } else { 80 });
        Self::of(
            family,
            &format!("{}://{}:{port}{}", base.scheme, base.host, base.path),
        )
    }

    /// The codex-pipe transport's key (CP §6.3): the Responses family and
    /// `codex-pipe://<sha16 of CODEX_HOME's real path>/<provider id>`. Two
    /// homes, or two providers in one home, never share seals, and a pipe
    /// seal never replays on the direct path, nor a direct one on the pipe.
    pub fn codex_pipe(codex_home: &Path, provider_id: &str) -> Self {
        let home = codex_home_key(codex_home);
        Self::of(
            Family::OpenAiResponses,
            &format!("codex-pipe://{home}/{provider_id}"),
        )
    }

    /// Bind an automatic gateway route to both its daemon and the
    /// separately resolved destination. Neither key contains credentials.
    pub(crate) fn for_gateway(&self, gateway: &Self) -> Self {
        Self::of(
            Family::OpenAiResponses,
            &format!("codex-gateway://{}/{}", self.as_str(), gateway.as_str()),
        )
    }

    /// The claude-session transport's key (CT §6.2): the Anthropic family
    /// and `claude-session://<sha16 of the config dir's real path>/<profile>/
    /// <ANTHROPIC_BASE_URL host, or "default">`. Its seals never replay on
    /// the direct path, nor a direct one on the transport, and two config
    /// dirs, profiles or hosts never share them.
    pub fn claude_session(config_dir: &Path, profile: &str, host: Option<&str>) -> Self {
        let dir = realpath_key(config_dir);
        let host = host.unwrap_or("default");
        Self::of(
            Family::Anthropic,
            &format!("claude-session://{dir}/{profile}/{host}"),
        )
    }

    fn of(family: Family, url: &str) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"quip-endpoint-v1\n");
        hasher.update(family.as_str().as_bytes());
        hasher.update(b"\n");
        hasher.update(url.as_bytes());
        Self(hex16(&hasher.finalize()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The first 16 hex characters of the SHA-256 of `codex_home`'s real path
/// (the path itself when it can't be resolved): how the codex-pipe
/// transport tells `CODEX_HOME`s apart in seals and leases (CP §6.3, §14.2).
pub(crate) fn codex_home_key(codex_home: &Path) -> String {
    realpath_key(codex_home)
}

/// The first 16 hex characters of the SHA-256 of `path`'s real path, or of
/// the path itself when it can't be resolved.
fn realpath_key(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    hex16(&Sha256::digest(real.as_os_str().as_bytes()))
}

/// The first 16 hex characters of a digest.
fn hex16(digest: &[u8]) -> String {
    let mut key = String::with_capacity(16);
    for byte in &digest[..8] {
        key.push_str(&format!("{byte:02x}"));
    }
    key
}

impl fmt::Debug for EndpointKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EndpointKey({})", self.0)
    }
}

impl fmt::Display for EndpointKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A destination guard (EP §4.1.7), run on every request before any byte is
/// sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guard {
    /// Refuse any credential or custom header value holding `sk-ant-oat`.
    ClaudeOauthShape,
    /// Refuse the ChatGPT backend: `chatgpt.com`, `chatgpt-staging.com` or a
    /// subdomain of either, `chat.openai.com`, or the host of the resolved
    /// `chatgpt_base_url`.
    ChatGptBackend,
    /// Refuse any header or query value holding a ChatGPT access token: a
    /// JWT whose payload has the `https://api.openai.com/auth` claim.
    ChatGptToken,
}

/// The OpenAI API's host, the Responses family's first party.
pub const OPENAI_API_HOST: &str = "api.openai.com";

/// One secret header: a credential slot or a custom header.
struct SecretHeader {
    name: HeaderName,
    /// The header value without any scheme word, or the command that gives
    /// it.
    value: CredentialValue,
    /// Written before the value, such as `Bearer `.
    prefix: &'static str,
    /// Where the value came from, for a refusal.
    source: String,
    /// The variable that set it, which names it in redacted output.
    variable: String,
    credential: bool,
}

/// A bearer credential of a Responses endpoint and where it came from.
#[derive(Debug)]
pub struct Bearer {
    /// The token, or the `[auth]` command that prints it.
    pub value: CredentialValue,
    /// The variable or setting that holds it, such as `CODEX_API_KEY` or
    /// `experimental_bearer_token`; it names the value in redacted output.
    pub variable: String,
    /// Where it came from, for messages: `CODEX_API_KEY from the
    /// environment`.
    pub source: String,
}

/// A header a provider's configuration adds, such as Codex's `http_headers`
/// and `env_http_headers`. The value is a secret.
#[derive(Debug)]
pub struct ProviderHeader {
    /// Lower case.
    pub name: String,
    pub value: Secret,
    /// Where it came from, for messages and redacted output, such as
    /// `env_http_headers of model_providers.gateway`.
    pub source: String,
}

/// What a Responses endpoint's requests need (EP §4.3.2, §4.3.4): requests
/// go to `<base_url>/responses` with the provider's query parameters.
#[derive(Debug)]
pub struct ResponsesEndpoint {
    /// The Codex provider id, for messages.
    pub provider_id: String,
    pub base_url: BaseUrl,
    pub bearer: Option<Bearer>,
    pub headers: Vec<ProviderHeader>,
    /// `query_params`, appended to every request. Values are secrets: a
    /// gateway can take a key there.
    pub query: Vec<(String, Secret)>,
    pub transport: TransportEnv,
    /// The host of the resolved `chatgpt_base_url`, refused like
    /// `chatgpt.com`.
    pub chatgpt_host: Option<String>,
}

impl ResponsesEndpoint {
    /// The endpoint a resolved Codex provider gives (EP §4.3.4): its
    /// bearer, headers and query parameters, labelled by where they came
    /// from.
    pub fn from_codex(endpoint: CodexEndpoint) -> Self {
        let CodexEndpoint {
            provider_id,
            base_url,
            bearer,
            headers,
            query,
            transport,
            chatgpt_host,
            ..
        } = endpoint;
        let bearer = bearer.map(|credential| Bearer {
            source: credential.label(&provider_id),
            variable: credential.variable,
            value: credential.value,
        });
        Self {
            provider_id,
            base_url,
            bearer,
            headers: headers
                .into_iter()
                .map(|header| ProviderHeader {
                    name: header.name,
                    value: header.value,
                    source: header.source,
                })
                .collect(),
            query,
            transport,
            chatgpt_host,
        }
    }
}

/// Everything one endpoint's requests need.
pub struct HttpPlan {
    family: Family,
    base: BaseUrl,
    key: EndpointKey,
    headers: Vec<SecretHeader>,
    /// Query parameters every request carries, after the request's own.
    query: Vec<QueryParam>,
    transport: TransportEnv,
    guards: Vec<Guard>,
    /// Hosts the ChatGPT backend guard refuses besides its own.
    refused_hosts: Vec<String>,
    /// The provider id messages name, when the family has one.
    provider_id: Option<String>,
    known_secrets: Vec<Secret>,
    idle_timeout: Duration,
    /// Told the label of a command a request has waited
    /// [`command::CommandKind::wait_notice`] for.
    wait_notice: Option<WaitNotice>,
    /// Replaces the kind's wait before the notice, for tests.
    wait_notice_after: Option<Duration>,
}

/// What a plan calls when a request has waited long for a credential
/// command, with the command's label, such as `apiKeyHelper in user
/// settings`.
pub type WaitNotice = Arc<dyn Fn(&str) + Send + Sync>;

/// The values one request's command headers carry, by header index.
type Fetched = Vec<Option<Fresh>>;

/// A query parameter every request carries.
struct QueryParam {
    name: String,
    value: Secret,
    /// The value as the URL carries it, when that differs from `value`
    /// ([`form_encoded`]): an error body that echoes the URL holds this
    /// form, so it is scrubbed and redacted too.
    encoded: Option<Secret>,
}

impl QueryParam {
    fn new(name: String, value: Secret) -> Self {
        let encoded = form_encoded(reveal(&value)).map(Secret::from_string);
        Self {
            name,
            value,
            encoded,
        }
    }

    /// The value, then its encoded form when that differs.
    fn values(&self) -> impl Iterator<Item = &str> {
        std::iter::once(reveal(&self.value)).chain(self.encoded.as_ref().map(reveal))
    }
}

/// `value` as [`HttpPlan::url`] writes it into a query, with the same
/// `application/x-www-form-urlencoded` serializer (`+` becomes `%2B`, `/`
/// `%2F`, `=` `%3D` and a space `+`), or `None` when that leaves it
/// unchanged.
fn form_encoded(value: &str) -> Option<String> {
    let mut url = Url::parse("http://query.invalid/").ok()?;
    url.query_pairs_mut().append_pair("v", value);
    let encoded = url.query()?.strip_prefix("v=")?;
    (encoded != value).then(|| encoded.to_owned())
}

impl fmt::Debug for HttpPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpPlan")
            .field("family", &self.family)
            .field("base", &self.base.as_string())
            .field("key", &self.key)
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|header| header.name.as_str())
                    .collect::<Vec<_>>(),
            )
            .field(
                "query",
                &self
                    .query
                    .iter()
                    .map(|param| param.name.as_str())
                    .collect::<Vec<_>>(),
            )
            .field(
                "transport",
                &self
                    .transport
                    .values
                    .iter()
                    .map(|(name, _, _)| *name)
                    .collect::<Vec<_>>(),
            )
            .field("guards", &self.guards)
            .finish()
    }
}

impl HttpPlan {
    /// A Claude endpoint's plan: the resolved credential slots, then the
    /// custom headers, with the OAuth-shape guard.
    pub fn claude(
        base: BaseUrl,
        auth: AuthPlan,
        headers: Vec<CustomHeader>,
        transport: TransportEnv,
    ) -> Self {
        let mut secret_headers = Vec::new();
        let credential =
            |name: &'static str, value: CredentialValue, prefix, origin: Origin| SecretHeader {
                name: HeaderName::from_static(name),
                value,
                prefix,
                source: origin.label(),
                variable: origin.variable.to_owned(),
                credential: true,
            };
        if let Some(bearer) = auth.bearer {
            secret_headers.push(credential(
                "authorization",
                bearer.value,
                "Bearer ",
                bearer.origin,
            ));
        }
        if let Some(key) = auth.api_key {
            secret_headers.push(credential("x-api-key", key.value, "", key.origin));
        }
        let mut invalid = Vec::new();
        for header in headers {
            match HeaderName::from_bytes(header.name.as_bytes()) {
                Ok(name) => secret_headers.push(SecretHeader {
                    name,
                    value: CredentialValue::Fixed(header.value),
                    prefix: "",
                    source: "ANTHROPIC_CUSTOM_HEADERS".to_owned(),
                    variable: "ANTHROPIC_CUSTOM_HEADERS".to_owned(),
                    credential: false,
                }),
                Err(_) => invalid.push(header.value),
            }
        }
        let key = EndpointKey::new(Family::Anthropic, &base);
        Self {
            family: Family::Anthropic,
            base,
            key,
            headers: secret_headers,
            query: Vec::new(),
            transport,
            guards: vec![Guard::ClaudeOauthShape],
            refused_hosts: Vec::new(),
            provider_id: None,
            // A header the resolver accepted but HTTP can't name is dropped,
            // and its value still scrubbed.
            known_secrets: invalid,
            idle_timeout: IDLE_READ_TIMEOUT,
            wait_notice: None,
            wait_notice_after: None,
        }
    }

    /// A Responses endpoint's plan (EP §4.3): the bearer credential, then
    /// the provider's headers, with the ChatGPT backend and token guards.
    pub fn responses(endpoint: ResponsesEndpoint) -> Self {
        let ResponsesEndpoint {
            provider_id,
            base_url,
            bearer,
            headers,
            query,
            transport,
            chatgpt_host,
        } = endpoint;
        let mut secret_headers = Vec::new();
        if let Some(bearer) = bearer {
            secret_headers.push(SecretHeader {
                name: reqwest::header::AUTHORIZATION,
                value: bearer.value,
                prefix: "Bearer ",
                source: bearer.source,
                variable: bearer.variable,
                credential: true,
            });
        }
        let mut invalid = Vec::new();
        for header in headers {
            match HeaderName::from_bytes(header.name.as_bytes()) {
                Ok(name) => secret_headers.push(SecretHeader {
                    name,
                    value: CredentialValue::Fixed(header.value),
                    prefix: "",
                    variable: header.source.clone(),
                    source: header.source,
                    credential: false,
                }),
                Err(_) => invalid.push(header.value),
            }
        }
        let refused_hosts = chatgpt_host
            .map(|host| normalize_host(&host))
            .filter(|host| !host.is_empty())
            .into_iter()
            .collect();
        let key = EndpointKey::new(Family::OpenAiResponses, &base_url);
        Self {
            family: Family::OpenAiResponses,
            base: base_url,
            key,
            headers: secret_headers,
            query: query
                .into_iter()
                .map(|(name, value)| QueryParam::new(name, value))
                .collect(),
            transport,
            guards: vec![Guard::ChatGptBackend, Guard::ChatGptToken],
            refused_hosts,
            provider_id: Some(provider_id),
            known_secrets: invalid,
            idle_timeout: IDLE_READ_TIMEOUT,
            wait_notice: None,
            wait_notice_after: None,
        }
    }

    /// Adds values to scrub from error text, such as the snapshot's other
    /// credentials and the settings layers' (EP §10.4).
    pub fn with_known_secrets(mut self, secrets: impl IntoIterator<Item = Secret>) -> Self {
        self.known_secrets.extend(secrets);
        self
    }

    /// Calls `notice` with a command's label when a request has waited
    /// [`command::CommandKind::wait_notice`] for it (EP §4.2.5: "waiting
    /// for apiKeyHelper" after 10 s).
    pub fn with_wait_notice(mut self, notice: WaitNotice) -> Self {
        self.wait_notice = Some(notice);
        self
    }

    /// Gives the notice after `after` instead of the kind's wait, for
    /// every kind; tests use it.
    pub fn with_wait_notice_after(mut self, after: Duration) -> Self {
        self.wait_notice_after = Some(after);
        self
    }

    /// The commands the plan's headers run, each once.
    pub fn commands(&self) -> Vec<&CommandCredential> {
        let mut commands: Vec<&CommandCredential> = Vec::new();
        for header in &self.headers {
            if let Some(command) = header.value.command()
                && !commands.iter().any(|known| known.same_entry(command))
            {
                commands.push(command);
            }
        }
        commands
    }

    /// Replaces the 300 s wait for headers and for each body read.
    pub fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    pub fn family(&self) -> Family {
        self.family
    }

    pub fn base(&self) -> &BaseUrl {
        &self.base
    }

    pub fn key(&self) -> &EndpointKey {
        &self.key
    }

    /// The idle read timeout of responses.
    pub fn idle_timeout(&self) -> Duration {
        self.idle_timeout
    }

    /// Whether the base URL is the family's own API host over https:
    /// `api.anthropic.com` for Claude, `api.openai.com` or its FedRAMP host
    /// `gov.api.openai.com` for Responses.
    pub fn is_first_party(&self) -> bool {
        match self.family {
            Family::Anthropic => self.base.is_first_party(),
            Family::OpenAiResponses => {
                self.base.scheme == "https"
                    && is_openai_api_host(&self.base.host)
                    && self.base.port.is_none_or(|port| port == 443)
            }
        }
    }

    /// Which credentials requests carry, for an authentication error: "the
    /// Bearer token from ANTHROPIC_AUTH_TOKEN from the environment", or
    /// `None` without any.
    pub fn credential_label(&self) -> Option<String> {
        let labels: Vec<String> = self
            .headers
            .iter()
            .filter(|header| header.credential)
            .map(|header| {
                let what = if header.name == "authorization" {
                    "the Bearer token"
                } else {
                    "the API key"
                };
                format!("{what} from {}", header.source)
            })
            .collect();
        (!labels.is_empty()).then(|| labels.join(" and "))
    }

    /// Scrubs provider text with the plan's known secrets, the values its
    /// commands printed lately and the credential-shape patterns.
    pub fn scrub(&self, text: &str) -> String {
        let recent: Vec<Arc<Secret>> = self
            .commands()
            .into_iter()
            .flat_map(CommandCredential::recent)
            .collect();
        let mut scrubber = self.scrubber();
        for value in &recent {
            scrubber.add(reveal(value));
        }
        scrubber.scrub(text)
    }

    /// The plan's fixed secrets plus the credential-shape patterns. It
    /// borrows the plan, so it lives no longer than a request; [`Self::scrub`]
    /// adds the commands' values.
    fn scrubber(&self) -> Scrubber<'_> {
        let mut scrubber = Scrubber::default();
        for header in &self.headers {
            if let Some(value) = header.value.fixed() {
                scrubber.add(reveal(value));
            }
        }
        for value in self.query.iter().flat_map(QueryParam::values) {
            scrubber.add(value);
        }
        for (name, value, _) in &self.transport.values {
            scrubber.add_env(name, reveal(value));
        }
        for secret in &self.known_secrets {
            scrubber.add(reveal(secret));
        }
        scrubber
    }

    /// The values the chat's `SecretRedactor` keeps out of tool and shell
    /// output (EP §10.3), named by the variable that set each: both
    /// credential slots (for a command, the values it printed lately, named
    /// by its kind), and each custom header or query parameter that
    /// carries a credential ([`quip_secrets::is_credential_header`]), a
    /// query value also in the encoded form the URL carries it in. A
    /// routing or tag header's value stays in tool output, which can hold a
    /// file the model edits next; [`Self::scrub`] still removes it from
    /// error text. The set gives no value back, so nothing outside this
    /// layer can print one.
    pub fn redaction_credentials(&self) -> Credentials {
        let mut credentials = Credentials::new();
        for header in &self.headers {
            let value = match &header.value {
                CredentialValue::Fixed(value) => reveal(value),
                CredentialValue::Command(command) => {
                    credentials.extend(&command.redaction_credentials());
                    continue;
                }
            };
            if header.credential {
                credentials.add(&header.variable, value);
            } else {
                credentials.add_header(&header.variable, header.name.as_str(), value);
            }
        }
        for param in &self.query {
            let value = reveal(&param.value);
            if quip_secrets::is_credential_header(&param.name, value) {
                for value in param.values() {
                    credentials.add("query_params", value.trim());
                }
            }
        }
        credentials
    }

    /// The label of a header for a refusal: a credential slot's source, or a
    /// custom header's source and name.
    fn header_source(header: &SecretHeader) -> String {
        if header.credential {
            header.source.clone()
        } else {
            format!("{} ({})", header.source, header.name)
        }
    }

    /// A header's value for this request: its fixed value, or what its
    /// command gave in `fetched`.
    fn header_value<'a>(&'a self, index: usize, fetched: &'a Fetched) -> &'a str {
        match (&self.headers[index].value, fetched.get(index)) {
            (CredentialValue::Fixed(value), _) => reveal(value),
            (CredentialValue::Command(_), Some(Some(fresh))) => reveal(&fresh.secret),
            (CredentialValue::Command(_), _) => "",
        }
    }

    /// Each header with its value for this request.
    fn header_values<'a>(
        &'a self,
        fetched: &'a Fetched,
    ) -> impl Iterator<Item = (&'a SecretHeader, &'a str)> {
        self.headers
            .iter()
            .enumerate()
            .map(move |(index, header)| (header, self.header_value(index, fetched)))
    }

    /// Takes each command's current value, running a command whose value is
    /// stale off the async worker. A failed command fails the request with
    /// [`ErrorKind::Authentication`].
    async fn fetch(&self) -> Result<Fetched, ModelError> {
        let mut fetched: Fetched = Vec::with_capacity(self.headers.len());
        for (index, header) in self.headers.iter().enumerate() {
            let fresh = match &header.value {
                CredentialValue::Fixed(_) => None,
                CredentialValue::Command(command) => {
                    // Both slots of one helper share its value.
                    let shared = self.headers[..index]
                        .iter()
                        .zip(&fetched)
                        .find(|(earlier, _)| {
                            earlier
                                .value
                                .command()
                                .is_some_and(|earlier| earlier.same_entry(command))
                        })
                        .and_then(|(_, fresh)| fresh.clone());
                    match shared {
                        Some(fresh) => Some(fresh),
                        None => Some(self.fetch_command(command).await?),
                    }
                }
            };
            fetched.push(fresh);
        }
        Ok(fetched)
    }

    async fn fetch_command(&self, command: &CommandCredential) -> Result<Fresh, ModelError> {
        let handle = command.clone();
        let mut task = tokio::task::spawn_blocking(move || handle.current());
        let after = self.wait_notice_after.or(command.kind().wait_notice());
        let joined = match (after, &self.wait_notice) {
            (Some(after), Some(notice)) => match tokio::time::timeout(after, &mut task).await {
                Ok(joined) => joined,
                Err(_) => {
                    notice(command.label());
                    task.await
                }
            },
            _ => task.await,
        };
        let failure = match joined {
            Ok(Ok(fresh)) => return Ok(fresh),
            Ok(Err(failure)) => failure,
            Err(_) => {
                return Err(ModelError::new(
                    ErrorKind::Authentication,
                    format!("Quip couldn't run {}", command.label()),
                ));
            }
        };
        let (code, text) = command::failure_reason(command.spec(), &failure);
        Err(ModelError {
            provider_code: Some(code.to_owned()),
            ..ModelError::new(ErrorKind::Authentication, self.scrub(&text))
        })
    }

    /// Marks rejected the command values `status` re-runs, and says whether
    /// there were any.
    fn reject(&self, status: StatusCode, fetched: &Fetched) -> bool {
        let mut rejected = false;
        for (header, fresh) in self.headers.iter().zip(fetched) {
            if let (Some(command), Some(fresh)) = (header.value.command(), fresh)
                && command.kind().rerun_statuses().contains(&status.as_u16())
            {
                command.reject(fresh.generation);
                rejected = true;
            }
        }
        rejected
    }

    /// Runs the destination guards over the destination and every secret
    /// header and query value, with the commands' values of this request.
    fn check_guards(&self, fetched: &Fetched) -> Result<(), ModelError> {
        for guard in &self.guards {
            match guard {
                Guard::ClaudeOauthShape => {
                    if let Some((header, _)) = self
                        .header_values(fetched)
                        .find(|(_, value)| value.contains(OAUTH_TOKEN_PREFIX))
                    {
                        let source = Self::header_source(header);
                        return Err(refusal(
                            guidance::CLAUDE_OAUTH_SHAPED_TOKEN.code,
                            guidance::CLAUDE_OAUTH_SHAPED_TOKEN.render(&[("source", &source)]),
                        ));
                    }
                }
                Guard::ChatGptBackend => {
                    if is_chatgpt_host(&self.base.host, &self.refused_hosts) {
                        let id = self.provider_id.as_deref().unwrap_or("openai");
                        return Err(refusal(
                            guidance::CODEX_CHATGPT_BACKEND.code,
                            guidance::CODEX_CHATGPT_BACKEND
                                .render(&[("id", id), ("host", &self.base.host)]),
                        ));
                    }
                }
                Guard::ChatGptToken => {
                    let header = self
                        .header_values(fetched)
                        .find(|(_, value)| holds_chatgpt_token(value))
                        .map(|(header, _)| Self::header_source(header));
                    let query = || {
                        self.query
                            .iter()
                            .find(|param| holds_chatgpt_token(reveal(&param.value)))
                            .map(|param| format!("query_params ({})", param.name))
                    };
                    if let Some(source) = header.or_else(query) {
                        return Err(refusal(
                            guidance::CODEX_CHATGPT_TOKEN.code,
                            guidance::CODEX_CHATGPT_TOKEN.render(&[("source", &source)]),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// `base + path`, with the request's query and then the plan's query
    /// parameters.
    fn url(&self, path: &str, query: Option<&str>) -> Result<Url, ModelError> {
        let mut url = format!("{}{path}", self.base.as_string());
        if let Some(query) = query {
            url.push('?');
            url.push_str(query);
        }
        let mut url = Url::parse(&url).map_err(|_| {
            ModelError::new(
                ErrorKind::InvalidRequest,
                format!("{} is not a usable endpoint URL", self.base.as_string()),
            )
        })?;
        if !self.query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for param in &self.query {
                pairs.append_pair(&param.name, reveal(&param.value));
            }
        }
        Ok(url)
    }
}

/// A refusal by a destination guard. Never retried.
fn refusal(code: &str, message: String) -> ModelError {
    ModelError {
        provider_code: Some(code.to_owned()),
        ..ModelError::new(ErrorKind::Refused, message)
    }
}

/// One request through the layer.
#[derive(Debug)]
pub struct HttpRequest {
    pub method: Method,
    /// Appended to the base URL's path, such as `/v1/messages`.
    pub path: &'static str,
    pub query: Option<String>,
    /// Non-secret protocol headers. A custom header of the same name is
    /// not sent with this request.
    pub headers: Vec<(HeaderName, HeaderValue)>,
    pub body: Option<Vec<u8>>,
    /// The wait for response headers; the plan's idle timeout when `None`.
    pub timeout: Option<Duration>,
}

impl HttpRequest {
    pub fn get(path: &'static str) -> Self {
        Self {
            method: Method::GET,
            path,
            query: None,
            headers: Vec::new(),
            body: None,
            timeout: None,
        }
    }

    pub fn post_json(path: &'static str, body: Vec<u8>) -> Self {
        Self {
            method: Method::POST,
            headers: vec![(
                reqwest::header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )],
            body: Some(body),
            ..Self::get(path)
        }
    }
}

/// What the layer reads from response headers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResponseSignals {
    /// A delta-seconds `retry-after`, at most ten minutes.
    pub retry_after_ms: Option<u64>,
    /// `x-should-retry: true` or `false`.
    pub should_retry: Option<bool>,
    /// `request-id`, or `x-request-id`.
    pub request_id: Option<String>,
    /// A non-first-party host sent the family's subscription rate-limit
    /// headers (`anthropic-ratelimit-unified-*` for Claude,
    /// `x-codex-primary-*` or `x-codex-secondary-*` for Responses), so it
    /// may route a subscription.
    pub subscription: bool,
}

impl ResponseSignals {
    fn read(headers: &HeaderMap, family: Family, first_party: bool) -> Self {
        let prefixes: &[&str] = match family {
            Family::Anthropic => &["anthropic-ratelimit-unified-"],
            Family::OpenAiResponses => &["x-codex-primary-", "x-codex-secondary-"],
        };
        let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        Self {
            retry_after_ms: text("retry-after").and_then(retry_after_ms),
            should_retry: text("x-should-retry").and_then(|value| {
                match value.trim().to_ascii_lowercase().as_str() {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => None,
                }
            }),
            request_id: text("request-id")
                .or_else(|| text("x-request-id"))
                .filter(|id| {
                    id.len() <= 128
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                })
                .map(str::to_owned),
            subscription: !first_party
                && headers.keys().any(|name| {
                    prefixes
                        .iter()
                        .any(|prefix| name.as_str().starts_with(prefix))
                }),
        }
    }
}

/// A response with a success status. Its body is read with
/// [`HttpBody::chunk`].
pub struct HttpResponse {
    pub status: StatusCode,
    pub signals: ResponseSignals,
    content_type: Option<String>,
    body: HttpBody,
}

impl fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("signals", &self.signals)
            .finish()
    }
}

impl HttpResponse {
    /// The media type, without parameters, in lower case.
    pub fn media_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    pub fn into_body(self) -> HttpBody {
        self.body
    }

    /// Reads the whole body, at most `limit` bytes.
    pub async fn bytes(self, limit: usize) -> Result<Vec<u8>, ModelError> {
        let mut body = self.body;
        let mut bytes = Vec::new();
        while let Some(chunk) = body
            .chunk()
            .await
            .map_err(|error| error.into_error(false))?
        {
            if bytes.len() + chunk.len() > limit {
                return Err(ModelError::new(
                    ErrorKind::LimitExceeded,
                    "the provider's response exceeded its size limit",
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

/// A response body read one chunk at a time, each read bounded by the idle
/// timeout. Dropping it closes the connection.
pub struct HttpBody {
    pub(crate) dispatched: std::time::Instant,
    response: Response,
    idle_timeout: Duration,
    read: usize,
}

/// Why a body read failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyError {
    /// No bytes within the idle timeout.
    Idle,
    /// The connection failed.
    Reset,
}

impl BodyError {
    /// The model error for a stream that failed this way, after output began
    /// (`started`) or before.
    pub fn into_error(self, started: bool) -> ModelError {
        let kind = if started {
            ErrorKind::UncertainResponse
        } else {
            ErrorKind::Transport
        };
        match self {
            Self::Idle => ModelError::transient(
                kind,
                "the provider sent nothing within the idle timeout",
                TransientCause::Timeout,
            ),
            Self::Reset => ModelError::transient(
                kind,
                "the provider's connection failed",
                if started {
                    TransientCause::StreamReset
                } else {
                    TransientCause::Connect
                },
            ),
        }
    }
}

impl HttpBody {
    /// The next chunk, `None` at the end of the body.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, BodyError> {
        match tokio::time::timeout(self.idle_timeout, self.response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                self.read = self.read.saturating_add(chunk.len());
                Ok(Some(chunk))
            }
            Ok(Ok(None)) => Ok(None),
            Ok(Err(_)) => Err(BodyError::Reset),
            Err(_) => Err(BodyError::Idle),
        }
    }

    /// Bytes read so far.
    pub fn read(&self) -> usize {
        self.read
    }
}

/// A response with an error status: at most 64 KiB of its body and the
/// signals from its headers. The body is unscrubbed provider text, which
/// can echo a credential, so `Debug` shows only its length.
#[derive(Clone)]
pub struct ErrorResponse {
    pub status: u16,
    pub signals: ResponseSignals,
    pub body: Vec<u8>,
}

impl fmt::Debug for ErrorResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ErrorResponse")
            .field("status", &self.status)
            .field("signals", &self.signals)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

/// What [`HttpClient::send`] returns.
#[derive(Debug)]
pub enum Sent {
    Success(HttpResponse),
    Failure(ErrorResponse),
}

/// The client of one plan. Cloning shares the connection pool.
#[derive(Clone)]
pub struct HttpClient {
    inner: Arc<Inner>,
}

struct Inner {
    plan: HttpPlan,
    client: Client,
}

impl fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClient")
            .field("plan", &self.inner.plan)
            .finish()
    }
}

impl HttpClient {
    /// Builds the plan's client: proxies, roots and the client certificate
    /// from its transport variables, no redirects, then the test egress
    /// guard.
    pub fn new(plan: HttpPlan) -> Result<Self, ModelError> {
        let mut builder = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(USER_AGENT)
            .no_proxy();
        for proxy in proxies(&plan.transport)? {
            builder = builder.proxy(proxy);
        }
        for certificate in extra_roots(&plan.transport)? {
            builder = builder.add_root_certificate(certificate);
        }
        if let Some(identity) = client_identity(&plan.transport)? {
            builder = builder.identity(identity);
        }
        // Never follow a redirect: it would carry the credential and custom
        // headers to whatever host the response names.
        let client = egress::guard(builder, Policy::none())
            .build()
            .map_err(|_| {
                ModelError::new(
                    ErrorKind::Transport,
                    "Quip couldn't set up the HTTP client for this provider",
                )
            })?;
        Ok(Self {
            inner: Arc::new(Inner { plan, client }),
        })
    }

    pub fn plan(&self) -> &HttpPlan {
        &self.inner.plan
    }

    /// Scrubs provider text with the plan's secrets, its commands' recent
    /// values and the patterns.
    pub fn scrub(&self, text: &str) -> String {
        self.inner.plan.scrub(text)
    }

    /// Sends a request. The commands' values are taken first, then the
    /// destination guards and the test egress guard run, so a refusal sends
    /// nothing. A status a command re-runs on (401, or 403 for
    /// `apiKeyHelper`) sends the request once more with the command's new
    /// value. An error status reads at most 64 KiB of the body.
    pub async fn send(&self, request: HttpRequest) -> Result<Sent, ModelError> {
        self.exchange(request, None, |sent| async move { Ok(sent) })
            .await
    }

    /// Sends a request as [`Self::send`] does and hands the outcome to
    /// `read`, which reads what it needs of the body. With `wait`, the
    /// network part of the exchange (sending, the response headers and
    /// `read`) must finish within it, or the exchange fails
    /// [`ErrorKind::Transport`] naming the host; a request sent once more
    /// after a rejected command value gets `wait` again.
    ///
    /// The credential commands run before that deadline starts, for each
    /// send: a slow `apiKeyHelper` or `ant` is never cut short by an
    /// endpoint's deadline, and a command that fails, or runs past its own
    /// timeout, fails the exchange with its own reason code, not as a host
    /// that didn't answer.
    pub async fn exchange<T, F, Fut>(
        &self,
        mut request: HttpRequest,
        wait: Option<Duration>,
        read: F,
    ) -> Result<T, ModelError>
    where
        F: FnOnce(Sent) -> Fut,
        Fut: Future<Output = Result<T, ModelError>>,
    {
        let plan = &self.inner.plan;
        let body = request.body.take().map(Bytes::from);
        let mut rerun = !plan.commands().is_empty();
        let mut read = Some(read);
        loop {
            let fetched = plan.fetch().await?;
            plan.check_guards(&fetched)?;
            let attempt = async {
                let dispatched = std::time::Instant::now();
                let response = self.send_once(&request, body.clone(), &fetched).await?;
                if rerun && plan.reject(response.status(), &fetched) {
                    // The rejected value's response is dropped unread, which
                    // closes its connection.
                    return Ok(None);
                }
                let sent = self.finish(response, request.timeout, dispatched).await?;
                let read = read.take().expect("an exchange reads one response");
                read(sent).await.map(Some)
            };
            let outcome = match wait {
                Some(wait) => tokio::time::timeout(wait, attempt)
                    .await
                    .unwrap_or_else(|_| Err(no_answer(&plan.base.host))),
                None => attempt.await,
            };
            match outcome? {
                Some(value) => return Ok(value),
                None => rerun = false,
            }
        }
    }

    /// Sends one request with this attempt's command values; `body` is the
    /// request's, which [`Self::send`] took out to send it again.
    async fn send_once(
        &self,
        request: &HttpRequest,
        body: Option<Bytes>,
        fetched: &Fetched,
    ) -> Result<Response, ModelError> {
        let plan = &self.inner.plan;
        let url = plan.url(request.path, request.query.as_deref())?;
        egress::check_url(&url)
            .map_err(|denied| ModelError::new(ErrorKind::Transport, denied.to_string()))?;
        let mut headers = HeaderMap::new();
        for (name, value) in &request.headers {
            headers.insert(name.clone(), value.clone());
        }
        for (header, header_value) in plan.header_values(fetched) {
            // The request's protocol headers (`accept`, `anthropic-version`,
            // `anthropic-beta`) win over a custom header of the same name,
            // as a per-request header wins over a default one in Claude
            // Code's client: the body is built for them.
            if !header.credential && headers.contains_key(&header.name) {
                continue;
            }
            let value = if header.prefix.is_empty() {
                HeaderValue::from_str(header_value)
            } else {
                let joined = Secret::from_string(format!("{}{header_value}", header.prefix));
                HeaderValue::from_str(reveal(&joined))
            };
            let Ok(mut value) = value else {
                return Err(ModelError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "the {} header from {} is not a valid HTTP header value",
                        header.name, header.source
                    ),
                ));
            };
            value.set_sensitive(true);
            if header.credential {
                headers.append(header.name.clone(), value);
            } else {
                headers.insert(header.name.clone(), value);
            }
        }
        let mut builder = self
            .inner
            .client
            .request(request.method.clone(), url)
            .headers(headers);
        if let Some(body) = body {
            builder = builder.body(body);
        }
        let wait = request.timeout.unwrap_or(plan.idle_timeout);
        let host = plan.base.host.clone();
        tokio::time::timeout(wait, builder.send())
            .await
            .map_err(|_| no_answer(&host))?
            .map_err(|error| {
                let cause = if error.is_timeout() {
                    TransientCause::Timeout
                } else {
                    TransientCause::Connect
                };
                let detail = if error.is_connect() {
                    "couldn't connect to"
                } else {
                    "failed to reach"
                };
                ModelError::transient(ErrorKind::Transport, format!("Quip {detail} {host}"), cause)
            })
    }

    /// Reads a response's status and signals, and at most 64 KiB of an
    /// error body.
    async fn finish(
        &self,
        response: Response,
        timeout: Option<Duration>,
        dispatched: std::time::Instant,
    ) -> Result<Sent, ModelError> {
        let plan = &self.inner.plan;
        let wait = timeout.unwrap_or(plan.idle_timeout);
        let status = response.status();
        let signals = ResponseSignals::read(response.headers(), plan.family, plan.is_first_party());
        if status.is_success() {
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(|value| {
                    value
                        .split(';')
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_ascii_lowercase()
                });
            return Ok(Sent::Success(HttpResponse {
                status,
                signals,
                content_type,
                body: HttpBody {
                    dispatched,
                    response,
                    idle_timeout: plan.idle_timeout,
                    read: 0,
                },
            }));
        }
        let mut body = HttpBody {
            dispatched,
            response,
            idle_timeout: plan.idle_timeout.min(wait.max(Duration::from_secs(1))),
            read: 0,
        };
        let mut bytes = Vec::new();
        // An error server may drip bytes: the read stops at the size limit,
        // at the first failed or idle read, or after the request's wait.
        let _ = tokio::time::timeout(wait, async {
            while let Ok(Some(chunk)) = body.chunk().await {
                let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(bytes.len());
                bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                if chunk.len() >= remaining {
                    break;
                }
            }
        })
        .await;
        Ok(Sent::Failure(ErrorResponse {
            status: status.as_u16(),
            signals,
            body: bytes,
        }))
    }
}

/// The transient error of a host that didn't answer within a deadline.
fn no_answer(host: &str) -> ModelError {
    ModelError::transient(
        ErrorKind::Transport,
        format!("{host} didn't answer within the timeout"),
        TransientCause::Timeout,
    )
}

/// Cuts scrubbed provider text to `limit` characters, marking the cut.
pub fn bound_chars(text: &str, limit: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// A provider code fit for display, by the journal's own rule
/// ([`quip_types::is_provider_code`]).
pub fn provider_code(code: &str) -> Option<String> {
    let code = code.trim();
    quip_types::is_provider_code(code).then(|| code.to_owned())
}

/// Whether a proxy applies to `https`, `http` or both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProxyScope {
    Https,
    Http,
    All,
}

/// The proxy variables in force, most specific first: lower case wins.
fn proxy_variables(transport: &TransportEnv) -> Vec<(ProxyScope, &'static str, &Secret)> {
    let set = |name: &'static str| {
        transport
            .get(name)
            .filter(|value| !value.is_empty())
            .map(|value| (name, value))
    };
    let pick = |lower: &'static str, upper: &'static str| set(lower).or_else(|| set(upper));
    [
        (ProxyScope::Https, "https_proxy", "HTTPS_PROXY"),
        (ProxyScope::Http, "http_proxy", "HTTP_PROXY"),
        (ProxyScope::All, "all_proxy", "ALL_PROXY"),
    ]
    .into_iter()
    .filter_map(|(scope, lower, upper)| {
        pick(lower, upper).map(|(name, value)| (scope, name, value))
    })
    .collect()
}

fn proxies(transport: &TransportEnv) -> Result<Vec<Proxy>, ModelError> {
    let no_proxy = ["no_proxy", "NO_PROXY"]
        .into_iter()
        .find_map(|name| transport.get(name).filter(|value| !value.is_empty()))
        .and_then(|value| NoProxy::from_string(reveal(value)));
    proxy_variables(transport)
        .into_iter()
        .map(|(scope, name, value)| {
            let url = reveal(value);
            if !is_http_proxy(url) {
                // reqwest is built without SOCKS support, and Claude Code
                // sends nothing through such a proxy either.
                return Err(ModelError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "{name} is not an http:// or https:// proxy URL; Quip, like Claude Code, \
                         sends no request through a SOCKS or other proxy"
                    ),
                ));
            }
            let proxy = match scope {
                ProxyScope::Https => Proxy::https(url),
                ProxyScope::Http => Proxy::http(url),
                ProxyScope::All => Proxy::all(url),
            };
            proxy
                .map(|proxy| proxy.no_proxy(no_proxy.clone()))
                .map_err(|_| {
                    ModelError::new(
                        ErrorKind::InvalidRequest,
                        format!("{name} is not a usable proxy URL"),
                    )
                })
        })
        .collect()
}

/// Whether a proxy value names an `http` or `https` proxy. A value without a
/// scheme, such as `proxy.example:3128`, is one: reqwest reads it as
/// `http://`. A value that doesn't parse is left to reqwest, which refuses
/// it as unusable.
fn is_http_proxy(value: &str) -> bool {
    match Url::parse(value.trim()) {
        Ok(url) if url.has_host() => matches!(url.scheme(), "http" | "https"),
        _ => true,
    }
}

/// Reads a PEM file named by a transport variable, at most 4 MiB.
fn read_pem(name: &str, source: EnvSource, path: &str) -> Result<Vec<u8>, ModelError> {
    let failure = || {
        ModelError::new(
            ErrorKind::InvalidRequest,
            format!(
                "Quip couldn't read the file {name} names (from {})",
                source.label()
            ),
        )
    };
    let path = Path::new(path);
    let metadata = std::fs::metadata(path).map_err(|_| failure())?;
    if !metadata.is_file() || metadata.len() > MAX_PEM_BYTES {
        return Err(failure());
    }
    std::fs::read(path).map_err(|_| failure())
}

fn source_of(transport: &TransportEnv, name: &str) -> EnvSource {
    transport
        .values
        .iter()
        .find(|(variable, _, _)| *variable == name)
        .map_or(EnvSource::Shell, |(_, _, source)| *source)
}

fn extra_roots(transport: &TransportEnv) -> Result<Vec<Certificate>, ModelError> {
    let mut roots = Vec::new();
    for name in [
        "SSL_CERT_FILE",
        "NODE_EXTRA_CA_CERTS",
        "CODEX_CA_CERTIFICATE",
    ] {
        let Some(path) = transport.get(name).filter(|value| !value.is_empty()) else {
            continue;
        };
        let source = source_of(transport, name);
        let bytes = read_pem(name, source, reveal(path))?;
        let certificates = Certificate::from_pem_bundle(&bytes)
            .ok()
            .filter(|certificates| !certificates.is_empty())
            .ok_or_else(|| {
                ModelError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "the file {name} names (from {}) holds no PEM certificate",
                        source.label()
                    ),
                )
            })?;
        roots.extend(certificates);
    }
    if let Some(dir) = transport
        .get("SSL_CERT_DIR")
        .filter(|value| !value.is_empty())
    {
        // OpenSSL's hashed directory: every readable PEM file counts, and
        // others are skipped, as OpenSSL skips them.
        if let Ok(entries) = std::fs::read_dir(reveal(dir)) {
            for entry in entries.flatten().take(MAX_CERT_DIR_FILES) {
                let path = entry.path();
                let small = entry
                    .metadata()
                    .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= MAX_PEM_BYTES);
                if !small {
                    continue;
                }
                if let Ok(bytes) = std::fs::read(&path)
                    && let Ok(certificates) = Certificate::from_pem_bundle(&bytes)
                {
                    roots.extend(certificates);
                }
            }
        }
    }
    Ok(roots)
}

fn client_identity(transport: &TransportEnv) -> Result<Option<Identity>, ModelError> {
    let certificate = transport
        .get("CLAUDE_CODE_CLIENT_CERT")
        .filter(|value| !value.is_empty());
    let key = transport
        .get("CLAUDE_CODE_CLIENT_KEY")
        .filter(|value| !value.is_empty());
    let (certificate, key) = match (certificate, key) {
        (None, None) => return Ok(None),
        (Some(certificate), Some(key)) => (certificate, key),
        _ => {
            return Err(ModelError::new(
                ErrorKind::InvalidRequest,
                "CLAUDE_CODE_CLIENT_CERT and CLAUDE_CODE_CLIENT_KEY must be set together",
            ));
        }
    };
    if transport
        .get("CLAUDE_CODE_CLIENT_KEY_PASSPHRASE")
        .is_some_and(|value| !value.is_empty())
    {
        return Err(ModelError::new(
            ErrorKind::Unsupported,
            "Quip can't use a client key with a passphrase yet; decrypt the key file \
             CLAUDE_CODE_CLIENT_KEY names",
        ));
    }
    let mut pem = read_pem(
        "CLAUDE_CODE_CLIENT_CERT",
        source_of(transport, "CLAUDE_CODE_CLIENT_CERT"),
        reveal(certificate),
    )?;
    pem.push(b'\n');
    let mut key_pem = read_pem(
        "CLAUDE_CODE_CLIENT_KEY",
        source_of(transport, "CLAUDE_CODE_CLIENT_KEY"),
        reveal(key),
    )?;
    pem.extend_from_slice(&key_pem);
    // Both copies of the key are zeroed once rustls holds its own.
    key_pem.fill(0);
    let identity = Identity::from_pem(&pem);
    pem.fill(0);
    let identity = identity.map_err(|_| {
        ModelError::new(
            ErrorKind::InvalidRequest,
            "CLAUDE_CODE_CLIENT_CERT and CLAUDE_CODE_CLIENT_KEY don't hold a PEM certificate \
             and its unencrypted key",
        )
    })?;
    Ok(Some(identity))
}

#[cfg(test)]
mod tests;
