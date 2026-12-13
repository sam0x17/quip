use super::{CALL_TIMEOUT, CLIENT_NAME, MAX_FRAME_BYTES, McpEndpoint, McpError};
use crate::native::{
    launch_check::{self, LaunchFile},
    shell::OwnedProcess,
};
use reqwest::Url;
use rmcp::{
    ClientHandler, ClientLifecycleMode, ClientServiceExt, RoleClient, ServiceError, ServiceExt,
    model::{ClientCapabilities, ClientConfig, Implementation, ProtocolVersion},
    service::{ClientInitializeError, NotificationContext, RunningService},
    transport::{
        async_rw::AsyncRwTransport,
        common::client_side_sse::SseRetryPolicy,
        streamable_http_client::{
            StreamableHttpClientTransport, StreamableHttpClientTransportConfig, StreamableHttpError,
        },
    },
};
use rustls_platform_verifier::BuilderVerifierExt;
use std::{
    error::Error,
    ffi::OsString,
    io,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub(super) enum ServerTarget {
    Stdio {
        executable: PathBuf,
        args: Vec<OsString>,
        cwd: PathBuf,
        environment: Vec<(OsString, OsString)>,
        verify: Vec<LaunchFile>,
    },
    Http {
        uri: Url,
        bearer_token: Option<String>,
    },
}

impl ServerTarget {
    pub(super) fn new(endpoint: McpEndpoint) -> Result<Self, McpError> {
        match endpoint {
            McpEndpoint::Stdio {
                executable,
                args,
                cwd,
                environment,
                verify,
            } => {
                if !executable.is_absolute() || !cwd.is_absolute() {
                    return Err(McpError::Configuration("stdio paths must be absolute"));
                }
                launch_check::check_launch(&verify, &executable, &args, &cwd)
                    .map_err(McpError::Configuration)?;
                if executable.as_os_str().as_encoded_bytes().contains(&0)
                    || cwd.as_os_str().as_encoded_bytes().contains(&0)
                    || args.iter().any(|arg| arg.as_encoded_bytes().contains(&0))
                    || environment.iter().any(|(key, value)| {
                        let key = key.as_encoded_bytes();
                        key.is_empty()
                            || key.contains(&b'=')
                            || key.contains(&0)
                            || value.as_encoded_bytes().contains(&0)
                    })
                {
                    return Err(McpError::Configuration(
                        "invalid stdio argument or environment",
                    ));
                }
                Ok(Self::Stdio {
                    executable,
                    args,
                    cwd,
                    environment,
                    verify,
                })
            }
            McpEndpoint::Http { url, bearer_token } => {
                let uri = Url::parse(&url)
                    .ok()
                    .filter(|uri| {
                        url.len() <= 4096
                            && matches!(uri.scheme(), "http" | "https")
                            && uri.has_host()
                            && uri.username().is_empty()
                            && uri.password().is_none()
                            && uri.fragment().is_none()
                    })
                    .ok_or(McpError::Configuration(
                        "expected an HTTP(S) URL without userinfo or fragment",
                    ))?;
                if let Some(token) = &bearer_token {
                    let local = uri.host_str().is_some_and(|host| {
                        host == "localhost"
                            || host
                                .trim_matches(['[', ']'])
                                .parse::<std::net::IpAddr>()
                                .is_ok_and(|ip| ip.is_loopback())
                    });
                    if uri.scheme() != "https" && !local {
                        return Err(McpError::Configuration(
                            "bearer credentials require HTTPS or loopback",
                        ));
                    }
                    if token.is_empty()
                        || token.len() > 8192
                        || !token.bytes().all(|byte| byte.is_ascii_graphic())
                    {
                        return Err(McpError::Configuration("invalid bearer credential"));
                    }
                }
                Ok(Self::Http { uri, bearer_token })
            }
        }
    }

    pub(super) async fn connect(&self) -> Result<Connection, McpError> {
        let handler = Handler::default();
        let (client, process) = match self {
            Self::Stdio {
                executable,
                args,
                cwd,
                environment,
                verify,
            } => {
                if !verify.is_empty() {
                    // Reading a changed file again can take a while, so it
                    // runs off the async workers.
                    let files = verify.clone();
                    tokio::task::spawn_blocking(move || launch_check::verify(&files))
                        .await
                        .map_err(|_| McpError::Spawn(io::ErrorKind::Other))??;
                }
                let child = crate::native::spawning::exclusive(|| {
                    Command::new(executable)
                        .args(args)
                        .current_dir(cwd)
                        .env_clear()
                        .envs(environment.iter().map(|(name, value)| (name, value)))
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .process_group(0)
                        .spawn()
                })
                .map_err(|error| McpError::Spawn(error.kind()))?;
                let mut process =
                    OwnedProcess::new(child).map_err(|error| McpError::Spawn(error.kind()))?;
                let (stdin, stdout) = process
                    .take_pipes()
                    .map_err(|error| McpError::Spawn(error.kind()))?;
                let transport = AsyncRwTransport::new_client(stdout, stdin)
                    .with_max_line_length(MAX_FRAME_BYTES);
                let client = handler
                    .serve(transport)
                    .await
                    .map_err(map_initialize_error)?;
                (client, Some(process))
            }
            Self::Http { uri, bearer_token } => {
                let mut config = StreamableHttpClientTransportConfig::with_uri(uri.as_str())
                    .max_concurrent_requests(1)
                    .control_request_timeout(Duration::from_secs(3))
                    .max_sse_event_size(MAX_FRAME_BYTES)
                    .max_json_response_size(MAX_FRAME_BYTES)
                    .max_error_response_size(0)
                    .reinit_on_expired_session(false);
                config.retry_config = Arc::new(StreamRetries);
                if let Some(token) = bearer_token {
                    config = config.auth_header(token);
                }
                let transport = StreamableHttpClientTransport::with_client(
                    http_client(uri.scheme() == "https")?,
                    config,
                );
                let client = handler
                    .serve_with_lifecycle(
                        transport,
                        ClientLifecycleMode::Auto {
                            preferred_versions: vec![ProtocolVersion::LATEST],
                            legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
                        },
                    )
                    .await
                    .map_err(map_initialize_error)?;
                (client, None)
            }
        };
        let version_supported = client.peer_info().is_some_and(|info| {
            ProtocolVersion::KNOWN_VERSIONS.contains(&info.protocol_version)
                && (!matches!(self, Self::Stdio { .. })
                    || info.protocol_version != ProtocolVersion::NO_INITIALIZE)
        });
        if !version_supported {
            return Err(McpError::Protocol(
                "server selected an unsupported protocol version",
            ));
        }
        client
            .set_response_cache_config(rmcp::ClientCacheConfig::disabled())
            .await;
        Ok(Connection {
            client,
            _process: process,
        })
    }
}

#[derive(Debug)]
struct StreamRetries;

impl SseRetryPolicy for StreamRetries {
    fn retry(&self, attempts: usize) -> Option<Duration> {
        (attempts < 3).then(|| Duration::from_secs(1 << attempts))
    }
}

fn http_client(https: bool) -> Result<reqwest::Client, McpError> {
    // Explicitly use the provider already linked by Quip's model client.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let builder = rustls::ClientConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .map_err(|_| McpError::Configuration("cannot configure TLS versions"))?;
    let builder = if https {
        builder
            .with_platform_verifier()
            .map_err(|_| McpError::Configuration("cannot configure platform TLS trust"))?
    } else {
        // Reqwest also builds a TLS connector for plain HTTP. The configured
        // endpoint is immutable and redirects are disabled.
        builder.with_root_certificates(rustls::RootCertStore::empty())
    };
    reqwest::Client::builder()
        .tls_backend_preconfigured(builder.with_no_client_auth())
        .https_only(https)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(10))
        .timeout(CALL_TIMEOUT)
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|_| McpError::Configuration("cannot start HTTP client"))
}

pub(super) struct Connection {
    pub(super) client: RunningService<RoleClient, Handler>,
    // Kill and reap the entire owned process group when this chat drops stdio.
    _process: Option<OwnedProcess>,
}

impl Connection {
    pub(super) fn is_connected(&self) -> bool {
        !self.client.is_closed() && !self.client.is_transport_closed()
    }

    pub(super) fn list_changed(&self) -> bool {
        self.client.service().list_changed.load(Ordering::Acquire)
    }

    pub(super) fn clear_list_change(&self) {
        self.client
            .service()
            .list_changed
            .store(false, Ordering::Release);
    }
}

#[derive(Default)]
pub(super) struct Handler {
    list_changed: AtomicBool,
}

impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new(CLIENT_NAME, env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }

    async fn on_tool_list_changed(&self, _: NotificationContext<RoleClient>) {
        self.list_changed.store(true, Ordering::Release);
    }
}

fn map_initialize_error(error: ClientInitializeError) -> McpError {
    match error {
        ClientInitializeError::TransportError { error, .. } => {
            map_transport_error(error.error.as_ref())
        }
        ClientInitializeError::LegacyFallbackFailed { fallback, .. } => {
            map_initialize_error(*fallback)
        }
        ClientInitializeError::Cancelled => McpError::Cancelled,
        ClientInitializeError::ConnectionClosed(_) => McpError::Disconnected,
        ClientInitializeError::JsonRpcError(error) => McpError::Remote(i64::from(error.code.0)),
        _ => McpError::Protocol("server did not negotiate a compatible protocol"),
    }
}

pub(super) fn map_service_error(error: ServiceError) -> McpError {
    match error {
        ServiceError::McpError(error) => McpError::Remote(i64::from(error.code.0)),
        ServiceError::TransportSend(error) => map_transport_error(error.error.as_ref()),
        ServiceError::TransportClosed => McpError::Disconnected,
        ServiceError::Cancelled { .. } => McpError::Cancelled,
        ServiceError::Timeout { .. } => McpError::Timeout,
        _ => McpError::Protocol("unexpected result type"),
    }
}

fn map_transport_error(mut error: &(dyn Error + 'static)) -> McpError {
    loop {
        if let Some(error) = error.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
            return match error {
                StreamableHttpError::AuthRequired(_)
                | StreamableHttpError::InsufficientScope(_) => McpError::Authentication,
                StreamableHttpError::HttpStatus(status) if matches!(status.status, 401 | 403) => {
                    McpError::Authentication
                }
                StreamableHttpError::HttpStatus(status) => McpError::Http(status.status),
                StreamableHttpError::SessionExpired => McpError::Expired,
                StreamableHttpError::ControlRequestTimeout
                | StreamableHttpError::SessionRecoveryTimeout => McpError::Timeout,
                StreamableHttpError::ResponseBodyTooLarge { .. } => McpError::ResponseLimit,
                StreamableHttpError::UnexpectedServerResponse(message) => {
                    // rmcp 3.12.1 formats bare 4xx responses instead of exposing
                    // their status in HttpStatus. Discard the server's body.
                    match message
                        .strip_prefix("HTTP ")
                        .and_then(|rest| rest.split_once(' '))
                        .filter(|(status, _)| status.len() == 3)
                        .and_then(|(status, _)| status.parse::<u16>().ok())
                    {
                        Some(401 | 403) => McpError::Authentication,
                        Some(status) => McpError::Http(status),
                        None => McpError::Protocol("invalid HTTP response"),
                    }
                }
                StreamableHttpError::UnexpectedContentType(_)
                | StreamableHttpError::Deserialize(_) => {
                    McpError::Protocol("invalid HTTP response")
                }
                _ => McpError::Disconnected,
            };
        }
        match error.source() {
            Some(source) => error = source,
            None => return McpError::Disconnected,
        }
    }
}
