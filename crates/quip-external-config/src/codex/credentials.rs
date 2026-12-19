//! Codex provider and credential selection (EP §4.3.2, §4.3.4), behind the
//! `credentials` feature.
//!
//! [`CodexConfig::load`] reads Codex's layers once, as
//! [`CodexConfigView::load`] does, and keeps the `[model_providers.<id>]`
//! tables, `openai_base_url` and `chatgpt_base_url` of the system, user,
//! profile and managed layers (project layers can't set them), with every
//! value that can hold a credential in a [`Secret`]. Tables merge key by key
//! across layers, as Codex merges its TOML layers, and a table of the same
//! id in `requirements.toml` then replaces the merged one, as Codex's
//! `model_provider_requirements::apply` does.
//!
//! [`resolve`] then decides, in order:
//!
//! 1. a file Codex can't read or parse, or a key of the wrong type, which
//!    Codex 0.175 refuses to start with: `Unsupported(codex.config_error)`;
//! 2. a legacy profile: `Unsupported(codex.legacy_profile)`;
//! 3. every provider table, the selected one first, as Codex's
//!    `validate_model_providers` checks them: a reserved id, an empty name,
//!    `aws` outside Amazon Bedrock, an `auth` command with another
//!    credential, or a Bedrock table changing more than Codex allows is
//!    `Unsupported(codex.provider_invalid)`, and a `wire_api` other than
//!    `responses` is `Unsupported(codex.wire_api)` for the selected
//!    provider and `codex.provider_invalid` for another;
//! 4. the provider id (requirements pin, else `model_provider`, else
//!    `openai`) and its table: a built-in or a defined custom provider, else
//!    `Unsupported(codex.provider_not_found)`; Amazon Bedrock, Google Cloud
//!    or `gateway_oauth`: `Unsupported(codex.cloud_provider)`;
//! 5. the base URL, its host mapped to ASCII, and the host guard:
//!    `Refused(codex.chatgpt_backend)` for the ChatGPT backend. There is no
//!    path rule, so a gateway on another host is direct;
//! 6. the credential: `env_key`, `experimental_bearer_token` (even empty,
//!    as Codex sends it), an `auth` command (a [`CredentialValue::Command`]
//!    the request path runs, EP §4.3.4), none when
//!    `requires_openai_auth` is false, Quip's `credential_env`,
//!    `CODEX_API_KEY`, else `NotConfigured(codex.needs_codex_login)`. A
//!    FedRAMP key moves a provider named `OpenAI` without its own base URL
//!    to [`FEDRAMP_API_BASE_URL`], as Codex's `resolve_api_provider` does;
//! 7. the headers and query parameters, and the token guard on every value:
//!    `Refused(codex.chatgpt_token)` for a ChatGPT access token. A FedRAMP
//!    key adds `X-OpenAI-Fedramp: true`, as Codex's bearer auth does;
//! 8. the transport variables and billing.
//!
//! An explicit `codex login status` can then refine
//! `codex.needs_codex_login` with [`CodexCredentials::refine`].
//!
//! Nothing here implements `Serialize` or `Clone`; values leave only through
//! [`Secret::expose`].

use super::guards;
use super::layers::{
    CodexConfigView, CodexInput, LayerKind, LayerVisitor, VisitedFile, is_profile_name,
};
use super::login::LoginState;
use super::models::printable_value;
use super::provider::{ProviderChoice, effective_provider, printable};
use crate::claude::credentials::{BaseUrl, Reason, TransportEnv, add_redaction};
use crate::claude::env::EnvSource;
use crate::{
    ConfigError, ConfigErrorKind, EnvView, FileKind, Notice, PathLabel, Secret,
    command::{self, CommandCredential, CommandSpec, CredentialValue},
    guidance, label,
    scrub::Scrubber,
};
use quip_secrets::Credentials;
use quip_types::Billing;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use toml_edit::{Item, TableLike};

/// The base URL Codex uses for an API credential.
pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

/// The OpenAI API's host, whose requests are metered.
pub const OPENAI_API_HOST: &str = "api.openai.com";

/// Where Codex sends a FedRAMP key for a provider named `OpenAI` without a
/// base URL of its own (`model-provider/src/provider.rs`).
pub const FEDRAMP_API_BASE_URL: &str = "https://gov.api.openai.com/v1";

/// [`FEDRAMP_API_BASE_URL`]'s host, metered like [`OPENAI_API_HOST`].
pub const FEDRAMP_API_HOST: &str = "gov.api.openai.com";

/// The header Codex adds to every request with a FedRAMP key.
pub const FEDRAMP_HEADER: &str = "x-openai-fedramp";

/// Whether `key` is an OpenAI FedRAMP API key, by Codex 0.175's prefixes
/// (`login/src/auth/api_key.rs`).
pub fn is_fedramp_api_key(key: &str) -> bool {
    key.starts_with("sk-proj-fedramp-") || key.starts_with("sk-svcacct-fedramp-")
}

/// Whether `host` is the OpenAI API: [`OPENAI_API_HOST`] or
/// [`FEDRAMP_API_HOST`].
pub fn is_openai_api_host(host: &str) -> bool {
    host == OPENAI_API_HOST || host == FEDRAMP_API_HOST
}

/// Codex's own default `chatgpt_base_url`.
pub const DEFAULT_CHATGPT_BASE_URL: &str = "https://chatgpt.com/backend-api/";

/// Codex's display name for OpenAI's provider. A provider with this name
/// gets OpenAI's catalog and encrypted reasoning, as in Codex.
pub const OPENAI_PROVIDER_NAME: &str = "OpenAI";

/// The transport variables Codex's HTTP client reads: the proxies and its
/// extra root certificates (`CODEX_CA_CERTIFICATE`, falling back to
/// `SSL_CERT_FILE`).
pub const TRANSPORT_ENV_NAMES: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "CODEX_CA_CERTIFICATE",
    "SSL_CERT_FILE",
];

/// One `[model_providers.<id>]` table, merged over the layers.
#[derive(Default)]
struct ProviderTable {
    name: Option<String>,
    base_url: Option<Secret>,
    env_key: Option<String>,
    env_key_instructions: Option<String>,
    bearer: Option<Secret>,
    auth: Option<AuthTable>,
    aws: bool,
    gateway_oauth: bool,
    wire_api: Option<String>,
    query_params: BTreeMap<String, Secret>,
    http_headers: BTreeMap<String, Secret>,
    /// Header name to variable name.
    env_http_headers: BTreeMap<String, String>,
    requires_openai_auth: Option<bool>,
    stream_idle_timeout_ms: Option<u64>,
    /// Every key any layer set, and whether the value that wins is
    /// `ModelProviderInfo::default()`'s, for the built-in providers' rules.
    keys: BTreeMap<String, bool>,
    /// The layer whose `base_url` wins.
    base_url_file: Option<PathLabel>,
    /// The layer whose `experimental_bearer_token` wins.
    bearer_file: Option<PathLabel>,
}

impl ProviderTable {
    /// Codex's deep merge: an upper layer's key replaces a lower one's, and
    /// the map-valued keys merge by name.
    fn merge(&mut self, upper: Self) {
        fn take<T>(lower: &mut Option<T>, upper: Option<T>) {
            if upper.is_some() {
                *lower = upper;
            }
        }
        take(&mut self.name, upper.name);
        take(&mut self.base_url, upper.base_url);
        take(&mut self.env_key, upper.env_key);
        take(&mut self.env_key_instructions, upper.env_key_instructions);
        take(&mut self.bearer, upper.bearer);
        take(&mut self.wire_api, upper.wire_api);
        take(&mut self.requires_openai_auth, upper.requires_openai_auth);
        take(
            &mut self.stream_idle_timeout_ms,
            upper.stream_idle_timeout_ms,
        );
        take(&mut self.base_url_file, upper.base_url_file);
        take(&mut self.bearer_file, upper.bearer_file);
        match (&mut self.auth, upper.auth) {
            (Some(lower), Some(upper)) => lower.merge(upper),
            (lower, upper @ Some(_)) => *lower = upper,
            (_, None) => {}
        }
        self.aws |= upper.aws;
        self.gateway_oauth |= upper.gateway_oauth;
        self.query_params.extend(upper.query_params);
        self.http_headers.extend(upper.http_headers);
        self.env_http_headers.extend(upper.env_http_headers);
        self.keys.extend(upper.keys);
    }

    /// Whether a key other than `allowed` holds a value that isn't Codex's
    /// default.
    fn changes_other_than(&self, allowed: &[&str]) -> bool {
        self.keys
            .iter()
            .any(|(key, default)| !default && !allowed.contains(&key.as_str()))
    }

    /// Every secret the table holds.
    fn secrets(&self) -> impl Iterator<Item = (&'static str, &Secret)> {
        self.bearer
            .iter()
            .map(|secret| ("experimental_bearer_token", secret))
            .chain(
                self.auth
                    .iter()
                    .flat_map(|auth| auth.args.iter().flatten())
                    .map(|arg| ("auth.args", arg)),
            )
            .chain(
                self.query_params
                    .values()
                    .map(|value| ("query_params", value)),
            )
            .chain(
                self.http_headers
                    .values()
                    .map(|value| ("http_headers", value)),
            )
    }
}

impl fmt::Debug for ProviderTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderTable")
            .field("keys", &self.keys)
            .field("base_url_file", &self.base_url_file)
            .field("bearer_file", &self.bearer_file)
            .finish_non_exhaustive()
    }
}

/// A provider's `[auth]` table (Codex's `ModelProviderAuthInfo`), merged
/// key by key over the layers as Codex merges its TOML. The command and its
/// arguments are secrets: an argument can carry one.
#[derive(Default)]
struct AuthTable {
    command: Option<Secret>,
    args: Option<Vec<Secret>>,
    /// Positive.
    timeout_ms: Option<u64>,
    /// 0 turns the scheduled refresh off.
    refresh_interval_ms: Option<u64>,
    /// Resolved against the folder of the file that sets it, with `~`
    /// expanded, as Codex resolves its `AbsolutePathBuf` keys per layer.
    cwd: Option<PathBuf>,
    /// The file whose `command` wins.
    file: Option<PathLabel>,
}

impl AuthTable {
    fn merge(&mut self, upper: Self) {
        fn take<T>(lower: &mut Option<T>, upper: Option<T>) {
            if upper.is_some() {
                *lower = upper;
            }
        }
        take(&mut self.command, upper.command);
        take(&mut self.args, upper.args);
        take(&mut self.timeout_ms, upper.timeout_ms);
        take(&mut self.refresh_interval_ms, upper.refresh_interval_ms);
        take(&mut self.cwd, upper.cwd);
        take(&mut self.file, upper.file);
    }
}

/// The credential-bearing keys of one file.
#[derive(Default)]
struct LayerSecrets {
    tables: BTreeMap<String, ProviderTable>,
    openai_base_url: Option<Secret>,
    chatgpt_base_url: Option<Secret>,
}

/// Everything Codex resolution reads, loaded once.
pub struct CodexConfig {
    pub view: CodexConfigView,
    /// Quip's `[providers.codex] profile`, as loaded.
    pub profile: Option<String>,
    /// Wrong-typed keys in provider tables, `openai_base_url` and
    /// `chatgpt_base_url`, dropped. They never hold a value. Codex 0.175
    /// refuses to start with any of them.
    pub errors: Vec<ConfigError>,
    tables: BTreeMap<String, ProviderTable>,
    openai_base_url: Option<(Secret, PathLabel)>,
    chatgpt_base_url: Option<(Secret, PathLabel)>,
}

impl fmt::Debug for CodexConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexConfig")
            .field("view", &self.view)
            .field("profile", &self.profile)
            .field("errors", &self.errors)
            .field("tables", &self.tables)
            .finish_non_exhaustive()
    }
}

impl CodexConfig {
    /// Reads Codex's layers once. `input.profile` is Quip's
    /// `[providers.codex] profile`.
    pub fn load(input: &CodexInput<'_>) -> Self {
        let mut files: Vec<(VisitedFile, PathLabel, LayerSecrets)> = Vec::new();
        let mut errors = Vec::new();
        let mut visit = |visited: VisitedFile,
                         path: &Path,
                         file: &PathLabel,
                         text: &str,
                         root: &dyn TableLike| {
            if visited == VisitedFile::Layer(LayerKind::Project) {
                return;
            }
            let mut reader = SecretReader {
                text,
                file,
                dir: path.parent().unwrap_or(Path::new("/")),
                env: input.env,
                errors: &mut errors,
            };
            let secrets = reader.layer(root, visited);
            files.push((visited, file.clone(), secrets));
        };
        let visitor: &mut LayerVisitor<'_> = &mut visit;
        let mut view = CodexConfigView::load_visiting(input, visitor);
        let precedence = |visited: &VisitedFile| match visited {
            VisitedFile::Layer(kind) => (0, *kind),
            VisitedFile::Requirements => (1, LayerKind::Managed),
        };
        files.sort_by_key(|(visited, _, _)| precedence(visited));
        let mut tables: BTreeMap<String, ProviderTable> = BTreeMap::new();
        let mut openai_base_url = None;
        let mut chatgpt_base_url = None;
        for (visited, file, secrets) in files {
            let required = visited == VisitedFile::Requirements;
            for (id, mut table) in secrets.tables {
                table.base_url_file = table.base_url.as_ref().map(|_| file.clone());
                table.bearer_file = table.bearer.as_ref().map(|_| file.clone());
                if let Some(auth) = &mut table.auth {
                    auth.file = auth.command.as_ref().map(|_| file.clone());
                }
                if required {
                    // A required table replaces the layers' table of its id
                    // whole (`model_provider_requirements::apply`).
                    tables.insert(id, table);
                } else {
                    tables.entry(id).or_default().merge(table);
                }
            }
            if !required && let Some(url) = secrets.openai_base_url {
                openai_base_url = Some((url, file.clone()));
            }
            if let Some(url) = secrets.chatgpt_base_url {
                chatgpt_base_url = Some((url, file.clone()));
            }
        }
        // Codex can't deserialize an `[auth]` table without a command, and
        // refuses to start.
        for table in tables.values() {
            if let Some(auth) = &table.auth
                && auth.command.is_none()
            {
                let file = auth
                    .file
                    .clone()
                    .unwrap_or_else(|| label(&input.home.path.join("config.toml"), input.env));
                errors.push(ConfigError::new(
                    file,
                    ConfigErrorKind::WrongType {
                        key_path: "model_providers.<id>.auth.command".into(),
                    },
                ));
            }
        }
        let profile = input.profile.map(str::to_owned);
        if let Some(name) = input.profile.filter(|name| is_profile_name(name))
            && !view
                .layers
                .iter()
                .any(|layer| layer.kind == LayerKind::Profile)
        {
            let path = input.home.path.join(format!("{name}.config.toml"));
            if !matches!(input.fs.kind(&path), Ok(FileKind::File)) {
                let file = label(&path, input.env);
                if !view.errors.iter().any(|error| error.file == file) {
                    view.notices.push(Notice {
                        code: guidance::CODEX_PROFILE_MISSING.code,
                        text: guidance::CODEX_PROFILE_MISSING
                            .render(&[("name", name), ("file", file.as_str())]),
                    });
                }
            }
        }
        Self {
            view,
            profile,
            errors,
            tables,
            openai_base_url,
            chatgpt_base_url,
        }
    }

    /// Whether the provider `id` is OpenAI's by name, as Codex decides it:
    /// the built-in `openai`, or a provider table named `OpenAI`. Its catalog
    /// applies to the models Quip lists.
    pub fn is_openai_provider(&self, id: &str) -> bool {
        match builtin(id) {
            Some(Builtin::OpenAi) => true,
            Some(_) => false,
            None => {
                self.tables.get(id).and_then(|table| table.name.as_deref())
                    == Some(OPENAI_PROVIDER_NAME)
            }
        }
    }

    /// A daemon thread runs outside the chat's environment. Only a custom
    /// provider with self-contained credentials can be shared automatically.
    /// In particular, never move a credential command to another process.
    pub fn shared_gateway(&self, endpoint: &CodexEndpoint) -> bool {
        self.profile.is_none()
            && self.tables.get(&endpoint.provider_id).is_some_and(|table| {
                table.env_key.is_none()
                    && table.auth.is_none()
                    && table.env_http_headers.is_empty()
                    && !table.gateway_oauth
            })
            && match &endpoint.bearer {
                Some(bearer) => bearer.source == CredentialSource::BearerToken,
                None => !endpoint.requires_openai_auth,
            }
    }

    /// The ids of the merged provider tables.
    pub fn provider_ids(&self) -> impl Iterator<Item = &str> {
        self.tables.keys().map(String::as_str)
    }

    /// The first problem Codex 0.175 refuses to start with: a requirements
    /// or layer file it can't read or parse, or a key of the wrong type in
    /// a layer or a provider table. While there is one, nothing from the
    /// configuration is used.
    pub fn refusal(&self) -> Option<&ConfigError> {
        self.view.refusal.as_ref().or(self.errors.first())
    }

    /// The scrubber for command stderr and error text (EP §10.4): the
    /// snapshot's known secrets, every secret in the provider tables and
    /// base URLs, and the snapshot values that `env_key`,
    /// `env_http_headers` and `credential_env` name.
    pub fn scrubber<'a>(
        &'a self,
        snapshot: &'a EnvView,
        credential_env: Option<&str>,
    ) -> Scrubber<'a> {
        let mut scrubber = Scrubber::from_env(snapshot);
        for table in self.tables.values() {
            for (_, secret) in table.secrets() {
                scrubber.add(secret.value());
            }
            if let Some(url) = &table.base_url {
                scrubber.add_url(url.value());
            }
            for variable in table.env_key.iter().chain(table.env_http_headers.values()) {
                if let Some(value) = snapshot.get(variable) {
                    scrubber.add(value);
                }
            }
        }
        for (url, _) in self.openai_base_url.iter().chain(&self.chatgpt_base_url) {
            scrubber.add_url(url.value());
        }
        if let Some(value) = credential_env.and_then(|name| snapshot.get(name)) {
            scrubber.add(value);
        }
        scrubber
    }

    /// The credential values a chat's redactor removes from tool and `!`
    /// command output (EP §10.3), whatever the resolution decides: every
    /// bearer token and query value in a provider table, each credential
    /// header value (`quip_secrets::is_credential_header`), the password and
    /// credential query values of every base URL, and the snapshot values
    /// that `env_key`, `env_http_headers` and Quip's `credential_env` name,
    /// whatever those variables are called. The snapshot's other credential
    /// variables are left to the redactor's own name rule.
    pub fn redaction_credentials(
        &self,
        snapshot: &EnvView,
        credential_env: Option<&str>,
    ) -> Credentials {
        let mut credentials = Credentials::new();
        for (name, value) in snapshot.iter() {
            if let (Some(name), Some(value)) = (name.to_str(), value.to_str()) {
                add_redaction(&mut credentials, name, value, false);
            }
        }
        for table in self.tables.values() {
            if let Some(bearer) = &table.bearer {
                credentials.add("experimental_bearer_token", bearer.value());
            }
            for value in table.query_params.values() {
                credentials.add("query_params", value.value());
            }
            for (header, value) in &table.http_headers {
                credentials.add_header("http_headers", header, value.value());
            }
            if let Some(url) = &table.base_url {
                for part in crate::scrub::url_credentials(url.value()) {
                    credentials.add("base_url", part);
                }
            }
            if let Some(variable) = &table.env_key
                && let Some(value) = snapshot.get(variable)
            {
                credentials.add(variable, value);
            }
            for (header, variable) in &table.env_http_headers {
                if let Some(value) = snapshot.get(variable) {
                    credentials.add_header(variable, header, value);
                }
            }
        }
        for (key, url) in [
            ("openai_base_url", &self.openai_base_url),
            ("chatgpt_base_url", &self.chatgpt_base_url),
        ] {
            if let Some((url, _)) = url {
                for part in crate::scrub::url_credentials(url.value()) {
                    credentials.add(key, part);
                }
            }
        }
        if let Some(name) = credential_env
            && let Some(value) = snapshot.get(name)
        {
            credentials.add(name, value);
        }
        credentials
    }
}

/// Reads the credential-bearing keys of one parsed file into secrets. A
/// wrong type drops the key and is reported by key path, never by value.
struct SecretReader<'a, 'e> {
    text: &'a str,
    file: &'a PathLabel,
    /// The file's folder, which a relative `auth.cwd` is under.
    dir: &'a Path,
    /// For `~` in `auth.cwd`.
    env: &'a EnvView,
    errors: &'e mut Vec<ConfigError>,
}

impl SecretReader<'_, '_> {
    fn wrong(&mut self, item: &Item, key_path: &str) {
        let kind = ConfigErrorKind::WrongType {
            key_path: key_path.to_owned(),
        };
        self.errors.push(match item.span() {
            Some(span) => ConfigError::at_offset(self.file.clone(), self.text, span.start, kind),
            None => ConfigError::new(self.file.clone(), kind),
        });
    }

    fn string(&mut self, table: &dyn TableLike, key: &str, key_path: &str) -> Option<String> {
        let item = table.get(key)?;
        match item.as_str() {
            Some(value) => Some(value.to_owned()),
            None => {
                self.wrong(item, key_path);
                None
            }
        }
    }

    fn secret(&mut self, table: &dyn TableLike, key: &str, key_path: &str) -> Option<Secret> {
        let item = table.get(key)?;
        match item.as_str() {
            Some(value) => Some(Secret::new(value)),
            None => {
                self.wrong(item, key_path);
                None
            }
        }
    }

    /// A table of strings; entries that are not strings are dropped and
    /// reported.
    fn map<T>(
        &mut self,
        table: &dyn TableLike,
        key: &str,
        key_path: &str,
        convert: impl Fn(&str) -> T,
    ) -> BTreeMap<String, T> {
        let mut map = BTreeMap::new();
        let Some(item) = table.get(key) else {
            return map;
        };
        let Some(inner) = item.as_table_like() else {
            self.wrong(item, key_path);
            return map;
        };
        for (name, value) in inner.iter() {
            match value.as_str() {
                Some(text) => {
                    map.insert(name.to_owned(), convert(text));
                }
                None => self.wrong(value, key_path),
            }
        }
        map
    }

    fn layer(&mut self, root: &dyn TableLike, visited: VisitedFile) -> LayerSecrets {
        let mut secrets = LayerSecrets {
            chatgpt_base_url: self.secret(root, "chatgpt_base_url", "chatgpt_base_url"),
            ..LayerSecrets::default()
        };
        if visited != VisitedFile::Requirements {
            secrets.openai_base_url = self
                .secret(root, "openai_base_url", "openai_base_url")
                .filter(|url| !url.value().trim().is_empty());
        }
        let Some(item) = root.get("model_providers") else {
            return secrets;
        };
        let Some(providers) = item.as_table_like() else {
            // `CodexConfigView` reports this one.
            return secrets;
        };
        for (id, item) in providers.iter() {
            let Some(table) = item.as_table_like() else {
                self.wrong(item, "model_providers.<id>");
                continue;
            };
            secrets.tables.insert(id.to_owned(), self.table(table));
        }
        secrets
    }

    fn table(&mut self, table: &dyn TableLike) -> ProviderTable {
        const PATH: &str = "model_providers.<id>.";
        /// `ModelProviderInfo`'s other typed keys, which only need the
        /// right type: Codex refuses a table that fails to deserialize.
        const STRINGS: [&str; 5] = [
            "model_catalog_url",
            "usage_url",
            "project_id",
            "location",
            "credential_file",
        ];
        const COUNTS: [&str; 3] = [
            "request_max_retries",
            "stream_max_retries",
            "websocket_connect_timeout_ms",
        ];
        const FLAGS: [&str; 2] = ["supports_websockets", "supports_standalone_web_search"];
        const TABLES: [&str; 4] = ["auth", "gateway_oauth", "aws", "capabilities"];
        let path = |key: &str| format!("{PATH}{key}");
        for (key, item) in table.iter() {
            let fits = if STRINGS.contains(&key) {
                item.is_str()
            } else if COUNTS.contains(&key) {
                item.as_integer().is_some_and(|value| value >= 0)
            } else if FLAGS.contains(&key) {
                item.is_bool()
            } else if TABLES.contains(&key) {
                item.is_table_like()
            } else {
                true
            };
            if !fits {
                self.wrong(item, &path(key));
            }
        }
        let mut provider = ProviderTable {
            name: self.string(table, "name", &path("name")),
            base_url: self.secret(table, "base_url", &path("base_url")),
            env_key: self.string(table, "env_key", &path("env_key")),
            env_key_instructions: self.string(
                table,
                "env_key_instructions",
                &path("env_key_instructions"),
            ),
            bearer: self.secret(
                table,
                "experimental_bearer_token",
                &path("experimental_bearer_token"),
            ),
            auth: table
                .get("auth")
                .and_then(Item::as_table_like)
                .map(|auth| self.auth(auth)),
            aws: table.contains_key("aws"),
            gateway_oauth: table.contains_key("gateway_oauth"),
            wire_api: self.string(table, "wire_api", &path("wire_api")),
            query_params: self.map(table, "query_params", &path("query_params"), Secret::new),
            http_headers: self.map(table, "http_headers", &path("http_headers"), Secret::new),
            env_http_headers: self.map(
                table,
                "env_http_headers",
                &path("env_http_headers"),
                str::to_owned,
            ),
            keys: table
                .iter()
                .map(|(key, item)| (key.to_owned(), is_default(key, item)))
                .collect(),
            ..ProviderTable::default()
        };
        if let Some(item) = table.get("requires_openai_auth") {
            match item.as_bool() {
                Some(value) => provider.requires_openai_auth = Some(value),
                None => self.wrong(item, &path("requires_openai_auth")),
            }
        }
        if let Some(item) = table.get("stream_idle_timeout_ms") {
            match item
                .as_integer()
                .and_then(|value| u64::try_from(value).ok())
            {
                Some(value) => provider.stream_idle_timeout_ms = Some(value),
                None => self.wrong(item, &path("stream_idle_timeout_ms")),
            }
        }
        provider
    }

    /// An `[auth]` table, typed as Codex's `ModelProviderAuthInfo`: a
    /// string `command`, string `args`, a positive `timeout_ms`, a
    /// non-negative `refresh_interval_ms` and a string `cwd`. Codex ignores
    /// other keys.
    fn auth(&mut self, table: &dyn TableLike) -> AuthTable {
        const PATH: &str = "model_providers.<id>.auth.";
        let path = |key: &str| format!("{PATH}{key}");
        let mut auth = AuthTable {
            command: self.secret(table, "command", &path("command")),
            ..AuthTable::default()
        };
        if let Some(item) = table.get("args") {
            let args = item.as_array().and_then(|array| {
                array
                    .iter()
                    .map(|value| value.as_str().map(Secret::new))
                    .collect::<Option<Vec<_>>>()
            });
            match args {
                Some(args) => auth.args = Some(args),
                None => self.wrong(item, &path("args")),
            }
        }
        for (key, slot, minimum) in [
            ("timeout_ms", &mut auth.timeout_ms, 1),
            ("refresh_interval_ms", &mut auth.refresh_interval_ms, 0),
        ] {
            if let Some(item) = table.get(key) {
                match item
                    .as_integer()
                    .and_then(|value| u64::try_from(value).ok())
                    .filter(|value| *value >= minimum)
                {
                    Some(value) => *slot = Some(value),
                    None => self.wrong(item, &path(key)),
                }
            }
        }
        if let Some(item) = table.get("cwd") {
            match item.as_str() {
                Some(cwd) => auth.cwd = Some(self.resolve(cwd)),
                None => self.wrong(item, &path("cwd")),
            }
        }
        auth
    }

    /// A path from this file as Codex's `AbsolutePathBuf` reads it: `~`
    /// and `~/…` under the home folder, a relative path under the file's
    /// folder.
    fn resolve(&self, value: &str) -> PathBuf {
        let home = crate::home_dir(self.env);
        let expanded = match (value.strip_prefix('~'), home) {
            (Some(""), Some(home)) => home,
            (Some(rest), Some(home)) if rest.starts_with('/') => {
                home.join(rest.trim_start_matches('/'))
            }
            _ => PathBuf::from(value),
        };
        normalize(&self.dir.join(expanded))
    }
}

/// `path` with `.` and `..` components folded, as Codex normalizes an
/// `AbsolutePathBuf`. `..` never climbs above the root.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normal.pop();
            }
            other => normal.push(other),
        }
    }
    normal
}

/// Whether `item` is `ModelProviderInfo::default()`'s value for `key`, as
/// Codex compares a `[model_providers.openai]` table: `name = ""`,
/// `wire_api = "responses"` and the flags at `false`. Any other key that is
/// present differs, since its default is absent.
fn is_default(key: &str, item: &Item) -> bool {
    match key {
        "name" => item.as_str() == Some(""),
        "wire_api" => item.as_str() == Some("responses"),
        "requires_openai_auth" | "supports_websockets" | "supports_standalone_web_search" => {
            item.as_bool() == Some(false)
        }
        _ => false,
    }
}

/// Where a credential came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    /// The provider's `env_key`.
    EnvKey,
    /// The provider's `experimental_bearer_token`.
    BearerToken,
    /// Quip's `[providers.codex] credential_env`.
    CredentialEnv,
    /// `CODEX_API_KEY`, which `codex exec` uses.
    CodexApiKey,
    /// The provider's `[auth]` command.
    AuthCommand,
}

/// The bearer credential and where it came from, as labels.
pub struct CodexCredential {
    /// The token, or the `[auth]` command that prints it.
    pub value: CredentialValue,
    pub source: CredentialSource,
    /// The variable, or `experimental_bearer_token`. Printable.
    pub variable: String,
    /// `environment`, or the file that holds the token.
    pub layer: String,
}

impl CodexCredential {
    /// `MY_KEY from the environment (env_key of model_providers.gateway)`.
    pub fn label(&self, provider_id: &str) -> String {
        let id = printable(provider_id);
        match self.source {
            CredentialSource::EnvKey => format!(
                "{} from the environment (env_key of model_providers.{id})",
                self.variable
            ),
            CredentialSource::BearerToken => format!(
                "experimental_bearer_token of model_providers.{id} in {}",
                self.layer
            ),
            CredentialSource::CredentialEnv => format!(
                "{} from the environment ([providers.codex] credential_env)",
                self.variable
            ),
            CredentialSource::CodexApiKey => "CODEX_API_KEY from the environment".into(),
            CredentialSource::AuthCommand => {
                format!("the auth command of model_providers.{id} in {}", self.layer)
            }
        }
    }

    /// The token when it is fixed at resolution.
    pub fn fixed(&self) -> Option<&Secret> {
        self.value.fixed()
    }
}

impl fmt::Debug for CodexCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexCredential")
            .field("source", &self.source)
            .field("variable", &self.variable)
            .field("layer", &self.layer)
            .field("value", &self.value)
            .finish()
    }
}

/// A header the provider adds; the value is a secret.
#[derive(Debug)]
pub struct CodexHeader {
    /// Lower case.
    pub name: String,
    pub value: Secret,
    /// `http_headers of model_providers.gateway`, for messages.
    pub source: String,
}

/// A usable Codex provider.
#[derive(Debug)]
pub struct CodexEndpoint {
    pub provider_id: String,
    /// The provider's `name`: `OpenAI` for OpenAI's provider.
    pub name: String,
    /// Where the base URL came from, as a label.
    pub base_url: BaseUrl,
    pub base_url_source: String,
    pub bearer: Option<CodexCredential>,
    pub headers: Vec<CodexHeader>,
    /// `query_params`, appended to every request; values are secrets.
    pub query: Vec<(String, Secret)>,
    pub transport: TransportEnv,
    /// The host of the resolved `chatgpt_base_url`, which the HTTP layer
    /// refuses as it refuses `chatgpt.com`.
    pub chatgpt_host: Option<String>,
    pub billing: Billing,
    pub requires_openai_auth: bool,
    pub stream_idle_timeout_ms: Option<u64>,
}

impl CodexEndpoint {
    /// Whether the provider is OpenAI's by name, as Codex decides it: its
    /// catalog applies and its encrypted reasoning is replayed.
    pub fn is_openai(&self) -> bool {
        self.name == OPENAI_PROVIDER_NAME
    }

    /// Provenance lines, labels only (EP §4.1.3).
    pub fn provenance(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "endpoint: {} ({})",
            self.base_url.as_string(),
            self.base_url_source
        )];
        match &self.bearer {
            Some(credential) => {
                lines.push(format!(
                    "credential: {} -> Authorization: Bearer",
                    credential.label(&self.provider_id)
                ));
                if credential.source == CredentialSource::CodexApiKey {
                    lines.push(
                        "note: interactive codex ignores CODEX_API_KEY; codex exec uses it".into(),
                    );
                }
            }
            None => lines.push("credential: none (requires_openai_auth = false)".into()),
        }
        if !self.headers.is_empty() {
            let names: Vec<_> = self
                .headers
                .iter()
                .map(|header| header.name.as_str())
                .collect();
            lines.push(format!("headers: {}", names.join(", ")));
        }
        if !self.query.is_empty() {
            let names: Vec<_> = self.query.iter().map(|(name, _)| name.as_str()).collect();
            lines.push(format!("query: {}", names.join(", ")));
        }
        lines
    }
}

#[derive(Debug)]
pub enum Verdict {
    Ready(Box<CodexEndpoint>),
    Unsupported(Reason),
    NotConfigured(Reason),
    Refused(Reason),
}

impl Verdict {
    /// The reason code; `None` when ready.
    pub fn code(&self) -> Option<&'static str> {
        self.reason().map(|reason| reason.code)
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

/// A resolution: the provider, the verdict and the notices it produced.
#[derive(Debug)]
pub struct CodexCredentials {
    pub provider: ProviderChoice,
    pub verdict: Verdict,
    pub notices: Vec<Notice>,
}

impl CodexCredentials {
    /// Refines `codex.needs_codex_login` with an explicit `codex login
    /// status` (EP §4.3.4 step 5.3). Every other verdict, and an answer that
    /// names no known login, is kept. `codex_home` is `CODEX_HOME`'s label.
    pub fn refine(mut self, state: LoginState, codex_home: &str) -> Self {
        if self.verdict.code() != Some(guidance::CODEX_NEEDS_CODEX_LOGIN.code) {
            return self;
        }
        let id = printable(&self.provider.id).to_owned();
        self.verdict = match state {
            LoginState::ChatGpt => Verdict::Unsupported(reason(guidance::CODEX_CHATGPT, &[])),
            LoginState::ApiKey => Verdict::Unsupported(reason(
                guidance::CODEX_API_KEY_LOGIN,
                &[("CODEX_HOME", codex_home)],
            )),
            LoginState::Token => Verdict::Unsupported(reason(guidance::CODEX_TOKEN_LOGIN, &[])),
            LoginState::CloudProvider => Verdict::Unsupported(reason(
                guidance::CODEX_CLOUD_PROVIDER,
                &[("id", &id), ("Bedrock/GCP", "Amazon Bedrock")],
            )),
            LoginState::NotLoggedIn => {
                Verdict::NotConfigured(reason(guidance::CODEX_NOT_LOGGED_IN, &[("id", &id)]))
            }
            LoginState::Other => return self,
        };
        self
    }
}

/// Quip's settings that resolution reads.
#[derive(Clone, Copy, Debug, Default)]
pub struct CodexOverrides<'a> {
    /// `[providers.codex] credential_env`.
    pub credential_env: Option<&'a str>,
}

/// The built-in providers and what Quip does with them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Builtin {
    OpenAi,
    /// Ollama or LM Studio, with the default port.
    Oss(u16),
    /// Amazon Bedrock or Google Cloud, by label.
    Cloud(&'static str),
}

/// Amazon Bedrock's label, for both of its ids.
const BEDROCK: &str = "Amazon Bedrock";

fn builtin(id: &str) -> Option<Builtin> {
    match id {
        "openai" => Some(Builtin::OpenAi),
        "ollama" => Some(Builtin::Oss(11_434)),
        "lmstudio" => Some(Builtin::Oss(1_234)),
        "amazon-bedrock" | "amazon-bedrock-runtime" => Some(Builtin::Cloud(BEDROCK)),
        "gcp" => Some(Builtin::Cloud("Google Cloud")),
        _ => None,
    }
}

/// Resolves the Codex provider and its credential. Reads no file and runs
/// nothing.
pub fn resolve(
    config: &CodexConfig,
    snapshot: &EnvView,
    overrides: CodexOverrides<'_>,
) -> CodexCredentials {
    let provider = effective_provider(&config.view);
    let mut notices = Vec::new();
    let verdict = verdict(config, snapshot, overrides, &provider, &mut notices);
    CodexCredentials {
        provider,
        verdict,
        notices,
    }
}

fn verdict(
    config: &CodexConfig,
    snapshot: &EnvView,
    overrides: CodexOverrides<'_>,
    provider: &ProviderChoice,
    notices: &mut Vec<Notice>,
) -> Verdict {
    if let Some(error) = config.refusal() {
        return Verdict::Unsupported(reason(
            guidance::CODEX_CONFIG_ERROR,
            &[("error", &error.to_string())],
        ));
    }
    if let Err(error) = config.view.check_profiles(config.profile.as_deref()) {
        return Verdict::Unsupported(Reason {
            code: guidance::CODEX_LEGACY_PROFILE.code,
            text: config.view.legacy_profile_text(
                &error,
                snapshot,
                guidance::CODEX_LEGACY_PROFILE_PROVIDER,
            ),
        });
    }
    let id = provider.id.as_str();
    let shown = printable(id);
    let table = config.tables.get(id);
    let kind = builtin(id);
    // Codex validates every table, whichever provider is selected, and
    // refuses to start if one fails (`validate_model_providers`).
    if let Some(verdict) = table
        .map(|table| (id, table))
        .into_iter()
        .chain(
            config
                .tables
                .iter()
                .filter(|(other, _)| other.as_str() != id)
                .map(|(other, table)| (other.as_str(), table)),
        )
        .find_map(|(table_id, table)| table_problem(table_id, table, table_id == id))
    {
        return verdict;
    }
    match (kind, table) {
        (Some(Builtin::Cloud(label)), _) => {
            return Verdict::Unsupported(reason(
                guidance::CODEX_CLOUD_PROVIDER,
                &[("id", shown), ("Bedrock/GCP", label)],
            ));
        }
        (None, None) => {
            return Verdict::Unsupported(reason(
                guidance::CODEX_PROVIDER_NOT_FOUND,
                &[("id", shown)],
            ));
        }
        (None, Some(table)) if table.gateway_oauth => {
            return Verdict::Unsupported(reason(
                guidance::CODEX_CLOUD_PROVIDER,
                &[("id", shown), ("Bedrock/GCP", "gateway OAuth")],
            ));
        }
        _ => {}
    }
    let custom = table.filter(|_| kind.is_none());

    // The base URL. `explicit` is false for the OpenAI API default, which a
    // FedRAMP key moves (step 6).
    let mut explicit = true;
    let (url, url_source) = match (kind, custom) {
        (Some(Builtin::OpenAi), _) => match &config.openai_base_url {
            Some((url, file)) => (url.value().to_owned(), format!("openai_base_url in {file}")),
            None => {
                explicit = false;
                (OPENAI_BASE_URL.to_owned(), "Codex's default".to_owned())
            }
        },
        (Some(Builtin::Oss(port)), _) => {
            match snapshot
                .get("CODEX_OSS_BASE_URL")
                .filter(|url| !url.trim().is_empty())
            {
                Some(url) => (
                    url.to_owned(),
                    "CODEX_OSS_BASE_URL from the environment".to_owned(),
                ),
                None => {
                    let configured = snapshot
                        .get("CODEX_OSS_PORT")
                        .filter(|port| !port.trim().is_empty())
                        .and_then(|port| port.parse::<u16>().ok());
                    (
                        format!("http://localhost:{}/v1", configured.unwrap_or(port)),
                        match configured {
                            Some(_) => "CODEX_OSS_PORT from the environment".to_owned(),
                            None => format!("Codex's default for {shown}"),
                        },
                    )
                }
            }
        }
        (_, Some(table)) => match &table.base_url {
            Some(url) => (
                url.value().to_owned(),
                format!(
                    "base_url of model_providers.{shown} in {}",
                    table
                        .base_url_file
                        .as_ref()
                        .map_or("Codex configuration", PathLabel::as_str)
                ),
            ),
            None => {
                explicit = false;
                (OPENAI_BASE_URL.to_owned(), "Codex's default".to_owned())
            }
        },
        _ => {
            explicit = false;
            (OPENAI_BASE_URL.to_owned(), "Codex's default".to_owned())
        }
    };
    let url = zeroize::Zeroizing::new(url);
    let Some(mut base_url) = guards::ascii_url(&url).as_deref().and_then(BaseUrl::parse) else {
        return Verdict::Unsupported(reason(
            guidance::CODEX_BASE_URL_INVALID,
            &[("id", shown), ("source", &url_source)],
        ));
    };
    let chatgpt_host = config
        .chatgpt_base_url
        .as_ref()
        .and_then(|(url, _)| guards::ascii_url(url.value()))
        .as_deref()
        .and_then(BaseUrl::parse)
        .map(|url| url.host)
        .filter(|host| !guards::is_chatgpt_host(host, &[]));
    let extra: Vec<String> = chatgpt_host.iter().cloned().collect();
    if guards::is_chatgpt_host(&base_url.host, &extra) {
        return Verdict::Refused(reason(
            guidance::CODEX_CHATGPT_BACKEND,
            &[("id", shown), ("host", &base_url.host)],
        ));
    }

    // The credential.
    let requires_openai_auth = match kind {
        Some(Builtin::OpenAi) => true,
        Some(Builtin::Oss(_) | Builtin::Cloud(_)) => false,
        None => custom.is_some_and(|table| table.requires_openai_auth == Some(true)),
    };
    let bearer = match credential(
        config,
        custom,
        snapshot,
        overrides,
        requires_openai_auth,
        shown,
    ) {
        Ok(bearer) => bearer,
        Err(verdict) => return verdict,
    };
    // A command's token meets the same guard on the request path, at every
    // refresh.
    if let Some(credential) = &bearer
        && let Some(secret) = credential.fixed()
        && guards::holds_chatgpt_token(secret.value())
    {
        return Verdict::Refused(reason(
            guidance::CODEX_CHATGPT_TOKEN,
            &[("source", &credential.label(id))],
        ));
    }
    let name = match kind {
        Some(Builtin::OpenAi) => OPENAI_PROVIDER_NAME.to_owned(),
        Some(Builtin::Oss(_)) => "gpt-oss".to_owned(),
        _ => custom
            .and_then(|table| table.name.clone())
            .unwrap_or_default(),
    };
    // Codex's `uses_fedramp_api_key` and `resolve_api_provider`: a FedRAMP
    // key goes to the FedRAMP API when the provider is OpenAI's by name and
    // sets no base URL. An `auth` command's token is never a FedRAMP key
    // there: Codex decides from the API key of its login.
    let fedramp = bearer
        .as_ref()
        .and_then(CodexCredential::fixed)
        .is_some_and(|secret| is_fedramp_api_key(secret.value()));
    let mut url_source = url_source;
    if fedramp
        && !explicit
        && name == OPENAI_PROVIDER_NAME
        && let Some(url) = BaseUrl::parse(FEDRAMP_API_BASE_URL)
    {
        base_url = url;
        url_source = "Codex's FedRAMP endpoint for a FedRAMP key".to_owned();
    }

    // Headers and query parameters.
    let mut headers: BTreeMap<String, CodexHeader> = BTreeMap::new();
    let mut add_header = |name: &str, value: &str, source: String| {
        let name = name.to_ascii_lowercase();
        let token = !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
        if !token || value.contains(['\r', '\n', '\0']) {
            return;
        }
        headers.insert(
            name.clone(),
            CodexHeader {
                name,
                value: Secret::new(value),
                source,
            },
        );
    };
    match (kind, custom) {
        (Some(Builtin::OpenAi), _) => {
            for (header, variable) in [
                ("openai-organization", "OPENAI_ORGANIZATION"),
                ("openai-project", "OPENAI_PROJECT"),
            ] {
                if let Some(value) = snapshot
                    .get(variable)
                    .filter(|value| !value.trim().is_empty())
                {
                    add_header(header, value, format!("{variable} from the environment"));
                }
            }
        }
        (_, Some(table)) => {
            for (name, value) in &table.http_headers {
                add_header(
                    name,
                    value.value(),
                    format!("http_headers of model_providers.{shown}"),
                );
            }
            for (name, variable) in &table.env_http_headers {
                if let Some(value) = snapshot
                    .get(variable)
                    .filter(|value| !value.trim().is_empty())
                {
                    add_header(
                        name,
                        value,
                        format!("env_http_headers of model_providers.{shown}"),
                    );
                }
            }
        }
        _ => {}
    }
    if bearer.is_some() {
        // The credential's own header wins, as in Codex.
        headers.remove("authorization");
    }
    if fedramp {
        // Codex's bearer auth adds it after the configured headers.
        headers.insert(
            FEDRAMP_HEADER.to_owned(),
            CodexHeader {
                name: FEDRAMP_HEADER.to_owned(),
                value: Secret::new("true"),
                source: "Codex, for a FedRAMP key".to_owned(),
            },
        );
    }
    let headers: Vec<CodexHeader> = headers.into_values().collect();
    let query: Vec<(String, Secret)> = custom
        .map(|table| {
            table
                .query_params
                .iter()
                .filter(|(name, _)| !name.is_empty())
                .map(|(name, value)| (name.clone(), value.duplicate()))
                .collect()
        })
        .unwrap_or_default();
    if let Some(header) = headers
        .iter()
        .find(|header| guards::holds_chatgpt_token(header.value.value()))
    {
        let source = format!("the {} header ({})", header.name, header.source);
        return Verdict::Refused(reason(
            guidance::CODEX_CHATGPT_TOKEN,
            &[("source", &source)],
        ));
    }
    if let Some((name, _)) = query
        .iter()
        .find(|(_, value)| guards::holds_chatgpt_token(value.value()))
    {
        let source = format!("the {name} query parameter of model_providers.{shown}");
        return Verdict::Refused(reason(
            guidance::CODEX_CHATGPT_TOKEN,
            &[("source", &source)],
        ));
    }
    if base_url.scheme == "http"
        && !base_url.is_loopback()
        && (bearer.is_some() || !headers.is_empty() || !query.is_empty())
    {
        notices.push(Notice {
            code: guidance::CODEX_PLAIN_HTTP.code,
            text: guidance::CODEX_PLAIN_HTTP.render(&[("host", &base_url.host)]),
        });
    }

    // Transport and billing.
    let mut transport = TransportEnv::default();
    let custom_ca = snapshot
        .get("CODEX_CA_CERTIFICATE")
        .is_some_and(|value| !value.is_empty());
    for &name in TRANSPORT_ENV_NAMES {
        if name == "SSL_CERT_FILE" && custom_ca {
            continue;
        }
        if let Some(value) = snapshot.get(name).filter(|value| !value.is_empty()) {
            transport
                .values
                .push((name, Secret::new(value), EnvSource::Shell));
        }
    }
    let billing = if base_url.scheme == "https"
        && is_openai_api_host(&base_url.host)
        && base_url.port.is_none_or(|port| port == 443)
    {
        Billing::Metered
    } else if !requires_openai_auth && bearer.is_none() && base_url.is_loopback() {
        Billing::Free
    } else {
        Billing::Unknown
    };
    Verdict::Ready(Box::new(CodexEndpoint {
        provider_id: id.to_owned(),
        name,
        base_url,
        base_url_source: url_source,
        bearer,
        headers,
        query,
        transport,
        chatgpt_host,
        billing,
        requires_openai_auth,
        stream_idle_timeout_ms: custom.and_then(|table| table.stream_idle_timeout_ms),
    }))
}

/// Why Codex 0.175 refuses the table `id`, as `validate_model_providers`
/// and the deserialization before it decide: a redefined built-in, an empty
/// name, `aws` outside Amazon Bedrock, an `auth` command with another
/// credential, a Bedrock table that changes more than Codex allows, or a
/// `wire_api` other than `responses`. `selected` is whether it is the
/// provider in use, which keeps `codex.wire_api` for that one.
fn table_problem(id: &str, table: &ProviderTable, selected: bool) -> Option<Verdict> {
    let shown = printable(id);
    let invalid = |problem: &str| {
        Some(Verdict::Unsupported(reason(
            guidance::CODEX_PROVIDER_INVALID,
            &[("id", shown), ("problem", problem)],
        )))
    };
    if let Some(wire_api) = table.wire_api.as_deref()
        && wire_api != "responses"
    {
        return if selected {
            Some(Verdict::Unsupported(reason(
                guidance::CODEX_WIRE_API,
                &[("id", shown), ("value", printable_value(wire_api))],
            )))
        } else {
            invalid("its wire_api isn't responses")
        };
    }
    let aws_conflict = table.aws
        && (table.env_key.is_some()
            || table.bearer.is_some()
            || table.auth.is_some()
            || table.requires_openai_auth == Some(true));
    match builtin(id) {
        Some(Builtin::OpenAi) if table.changes_other_than(&["model_catalog_url"]) => {
            invalid("a [model_providers.openai] table may change only model_catalog_url")
        }
        Some(Builtin::Oss(_)) => invalid("ollama and lmstudio are built in and can't be redefined"),
        Some(Builtin::Cloud(BEDROCK)) => {
            if table.changes_other_than(&["base_url", "auth", "aws", "http_headers"]) {
                invalid(
                    "an Amazon Bedrock table may change only base_url, auth, aws and http_headers",
                )
            } else if aws_conflict {
                invalid(
                    "aws can't be combined with env_key, experimental_bearer_token, auth or requires_openai_auth",
                )
            } else {
                None
            }
        }
        Some(Builtin::Cloud(_)) if table.aws => invalid("aws is only for amazon-bedrock"),
        Some(_) => None,
        None if table
            .name
            .as_deref()
            .is_none_or(|name| name.trim().is_empty()) =>
        {
            invalid("its name is empty")
        }
        None if table.aws => invalid("aws is only for amazon-bedrock"),
        None if table
            .auth
            .as_ref()
            .and_then(|auth| auth.command.as_ref())
            .is_some_and(|command| command.value().trim().is_empty()) =>
        {
            invalid("its auth.command is empty")
        }
        None if table.auth.is_some()
            && (table.env_key.is_some()
                || table.bearer.is_some()
                || table.requires_openai_auth == Some(true)) =>
        {
            invalid(
                "auth can't be combined with env_key, experimental_bearer_token or requires_openai_auth",
            )
        }
        None => None,
    }
}

/// Step 6: the bearer credential, `None` when the provider needs none, or
/// the verdict that ends resolution.
fn credential(
    config: &CodexConfig,
    table: Option<&ProviderTable>,
    snapshot: &EnvView,
    overrides: CodexOverrides<'_>,
    requires_openai_auth: bool,
    shown: &str,
) -> Result<Option<CodexCredential>, Verdict> {
    let from_env = |variable: &str, source: CredentialSource| {
        snapshot
            .get(variable)
            .filter(|value| !value.trim().is_empty())
            .map(|value| CodexCredential {
                value: CredentialValue::Fixed(Secret::new(value)),
                source,
                variable: printable_variable(variable).to_owned(),
                layer: "environment".into(),
            })
    };
    if let Some(table) = table {
        if let Some(variable) = &table.env_key {
            return match from_env(variable, CredentialSource::EnvKey) {
                Some(credential) => Ok(Some(credential)),
                None => Err(Verdict::NotConfigured(reason(
                    guidance::CODEX_MISSING_ENV_KEY,
                    &[
                        ("id", shown),
                        ("VAR", printable_variable(variable)),
                        (
                            "env_key_instructions",
                            &instructions(table.env_key_instructions.as_deref()),
                        ),
                    ],
                ))),
            };
        }
        // Present is enough: Codex sends even an empty token
        // (`bearer_auth_for_provider`) and never falls back to its login.
        if let Some(bearer) = &table.bearer {
            return Ok(Some(CodexCredential {
                value: CredentialValue::Fixed(bearer.duplicate()),
                source: CredentialSource::BearerToken,
                variable: "experimental_bearer_token".into(),
                layer: table
                    .bearer_file
                    .as_ref()
                    .map_or_else(|| "Codex configuration".into(), ToString::to_string),
            }));
        }
        if let Some(auth) = &table.auth
            && let Some(command) = &auth.command
        {
            let spec = CommandSpec::codex_auth(
                shown,
                command,
                auth.args.as_deref().unwrap_or_default(),
                auth.cwd.clone().unwrap_or_else(|| config.view.home.clone()),
                auth.timeout_ms
                    .map_or(command::CODEX_AUTH_TIMEOUT, Duration::from_millis),
                match auth.refresh_interval_ms {
                    None => Some(command::CODEX_AUTH_REFRESH),
                    Some(0) => None,
                    Some(ms) => Some(Duration::from_millis(ms)),
                },
                snapshot,
                &config.scrubber(snapshot, overrides.credential_env),
            );
            return Ok(Some(CodexCredential {
                value: CredentialValue::Command(CommandCredential::standalone(spec)),
                source: CredentialSource::AuthCommand,
                variable: "auth.command".into(),
                layer: auth
                    .file
                    .as_ref()
                    .map_or_else(|| "Codex configuration".into(), ToString::to_string),
            }));
        }
    }
    if !requires_openai_auth {
        return Ok(None);
    }
    if let Some(variable) = overrides.credential_env
        && let Some(credential) = from_env(variable, CredentialSource::CredentialEnv)
    {
        return Ok(Some(credential));
    }
    if let Some(value) = snapshot
        .get("CODEX_API_KEY")
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Ok(Some(CodexCredential {
            value: CredentialValue::Fixed(Secret::new(value)),
            source: CredentialSource::CodexApiKey,
            variable: "CODEX_API_KEY".into(),
            layer: "environment".into(),
        }));
    }
    if let Some(variable) = overrides.credential_env {
        return Err(Verdict::NotConfigured(reason(
            guidance::CODEX_MISSING_ENV_KEY,
            &[
                ("id", shown),
                ("VAR", printable_variable(variable)),
                (
                    "env_key_instructions",
                    "[providers.codex] credential_env names it.",
                ),
            ],
        )));
    }
    Err(Verdict::NotConfigured(reason(
        guidance::CODEX_NEEDS_CODEX_LOGIN,
        &[("id", shown)],
    )))
}

/// Variable names come from files: print only plain ones.
fn printable_variable(name: &str) -> &str {
    let plain = (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if plain { name } else { "<VAR>" }
}

/// `env_key_instructions` as the guidance shows it: control characters
/// become spaces, and it is cut to 512 characters.
fn instructions(text: Option<&str>) -> String {
    let text: String = text
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(512)
        .collect();
    text.trim().to_owned()
}

fn reason(guidance: guidance::Guidance, substitutions: &[(&str, &str)]) -> Reason {
    Reason {
        code: guidance.code,
        text: guidance.render(substitutions).trim_end().to_owned(),
    }
}
