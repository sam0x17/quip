use super::{
    Artifact, DownloadError, DownloadOptions, TransportFailure,
    resolve::{ClassifyingResolver, DnsFailure, chain_contains},
};
use crate::ProxyPolicy;
use reqwest::{
    Client, Response, StatusCode, Url,
    dns::Resolve,
    header::{
        ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG,
        HeaderMap, HeaderName, HeaderValue, IF_RANGE, RANGE,
    },
    redirect::Policy,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const MAX_REDIRECTS: usize = 10;
const MAX_ETAG_BYTES: usize = 1024;

pub(super) struct Transfer {
    pub response: Response,
    pub offset: u64,
    pub etag: Option<String>,
}

/// How the client reaches servers. Production uses the system resolver and
/// the redirect rules below; tests script DNS and may redirect between
/// loopback origins, which stand in for a CDN host.
#[derive(Clone)]
pub(crate) struct Network {
    pub resolver: Arc<dyn Resolve>,
    pub loopback_redirects: bool,
}

impl Network {
    pub(crate) fn system() -> Self {
        Self {
            resolver: ClassifyingResolver::system(),
            loopback_redirects: false,
        }
    }
}

pub(super) fn client(
    options: &DownloadOptions,
    network: &Network,
) -> Result<Client, DownloadError> {
    if options.connect_timeout.is_zero() || options.read_timeout.is_zero() {
        return Err(DownloadError::InvalidOptions(
            "download timeouts must be nonzero",
        ));
    }
    let loopback_redirects = network.loopback_redirects;
    let builder = Client::builder()
        .connect_timeout(options.connect_timeout)
        .read_timeout(options.read_timeout)
        .pool_max_idle_per_host(0)
        .referer(false)
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .dns_resolver(ClassifyingResolver::wrapping(network.resolver.clone()))
        .redirect(Policy::custom(move |attempt| {
            if let Some(previous) = attempt.previous().last()
                && attempt.previous().len() <= MAX_REDIRECTS
                && allowed_redirect(previous, attempt.url(), loopback_redirects)
            {
                return attempt.follow();
            }
            attempt.stop()
        }));
    let builder = match &options.proxy {
        ProxyPolicy::Disabled => builder.no_proxy(),
        ProxyPolicy::Environment => builder,
        ProxyPolicy::Explicit(url) => builder.no_proxy().proxy(
            reqwest::Proxy::all(url)
                .map_err(|_| DownloadError::InvalidOptions("invalid download proxy"))?,
        ),
    };
    builder
        .build()
        .map_err(|_| DownloadError::Transport(TransportFailure::Other))
}

/// Classify a failed request by its cause. The order matters: a DNS or TLS
/// failure also counts as a connect failure to reqwest.
pub(crate) fn classify_request_error(error: &reqwest::Error) -> TransportFailure {
    if chain_contains(error, &|cause| cause.is::<DnsFailure>()) {
        TransportFailure::Dns
    } else if chain_contains(error, &|cause| cause.is::<rustls::Error>()) {
        TransportFailure::Tls
    } else if error.is_timeout() {
        TransportFailure::Timeout
    } else if error.is_connect() {
        TransportFailure::Connect
    } else if error.is_request() {
        // The connection was established, then closed or reset before a
        // complete response arrived.
        TransportFailure::Interrupted
    } else {
        TransportFailure::Other
    }
}

/// Classify a failed body read: a timeout, or a connection cut mid-transfer.
pub(crate) fn classify_body_error(error: &reqwest::Error) -> TransportFailure {
    if error.is_timeout() {
        TransportFailure::Timeout
    } else {
        TransportFailure::Interrupted
    }
}

fn allowed_redirect(previous: &Url, next: &Url, loopback_redirects: bool) -> bool {
    if next.host_str().is_none()
        || !next.username().is_empty()
        || next.password().is_some()
        || next.fragment().is_some()
    {
        return false;
    }
    // A fully HTTPS hop can change hosts, in which case reqwest strips
    // Authorization. For loopback HTTP fixtures require the same origin.
    match previous.scheme() {
        "https" => next.scheme() == "https",
        "http" if loopback_redirects => next.scheme() == "http" && super::is_loopback(next),
        "http" => next.origin() == previous.origin(),
        _ => false,
    }
}

/// Start a transfer. `host` is updated to the host of each request that
/// answered or failed, which can be a redirect target. Only the host is kept:
/// redirect URLs can carry signed query strings.
pub(super) async fn transfer(
    client: &Client,
    artifact: &Artifact,
    resume: Option<(u64, &str)>,
    cancel: &CancellationToken,
    host: &mut Option<String>,
) -> Result<Transfer, DownloadError> {
    if let Some((offset, etag)) =
        resume.filter(|(offset, etag)| (1..artifact.size).contains(offset) && strong_etag(etag))
    {
        let response = request(client, artifact, Some((offset, etag)), cancel, host).await?;
        match response.status() {
            StatusCode::PARTIAL_CONTENT => {
                if validate_resume(response.headers(), offset, artifact.size, etag).is_ok() {
                    return Ok(Transfer {
                        response,
                        offset,
                        etag: Some(etag.to_owned()),
                    });
                }
            }
            StatusCode::OK => return full_transfer(response, artifact.size),
            StatusCode::PRECONDITION_FAILED | StatusCode::RANGE_NOT_SATISFIABLE => {}
            status => return Err(DownloadError::HttpStatus(status.as_u16())),
        }
        // A validator or representation mismatch invalidates the attempted
        // append. Retry once without Range, before opening the partial for writes.
    }
    let response = request(client, artifact, None, cancel, host).await?;
    full_transfer(response, artifact.size)
}

async fn request(
    client: &Client,
    artifact: &Artifact,
    resume: Option<(u64, &str)>,
    cancel: &CancellationToken,
    host: &mut Option<String>,
) -> Result<Response, DownloadError> {
    let mut request = client
        .get(artifact.url.clone())
        .header(ACCEPT_ENCODING, "identity");
    if let Some(token) = &artifact.authorization {
        request = request.header(AUTHORIZATION, token);
    }
    if let Some((offset, etag)) = resume {
        let mut validator = HeaderValue::from_str(etag)
            .map_err(|_| DownloadError::Protocol("invalid saved download validator"))?;
        validator.set_sensitive(true);
        request = request
            .header(RANGE, format!("bytes={offset}-"))
            .header(IF_RANGE, validator);
    }
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(DownloadError::Cancelled),
        response = request.send() => response,
    };
    match response {
        Ok(response) => {
            *host = response.url().host_str().map(str::to_owned);
            Ok(response)
        }
        Err(error) => {
            *host = error
                .url()
                .unwrap_or(&artifact.url)
                .host_str()
                .map(str::to_owned);
            Err(DownloadError::Transport(classify_request_error(&error)))
        }
    }
}

fn full_transfer(response: Response, size: u64) -> Result<Transfer, DownloadError> {
    match response.status() {
        StatusCode::OK => {}
        StatusCode::PARTIAL_CONTENT => {
            return Err(DownloadError::Protocol(
                "unsolicited partial download response",
            ));
        }
        status => return Err(DownloadError::HttpStatus(status.as_u16())),
    }
    let headers = response.headers();
    validate_representation(headers, size)?;
    if singleton(headers, CONTENT_RANGE)?.is_some() {
        return Err(DownloadError::Protocol(
            "full download response has a content range",
        ));
    }
    let etag = singleton(headers, ETAG)?
        .and_then(|value| value.to_str().ok())
        .filter(|value| strong_etag(value))
        .map(str::to_owned);
    Ok(Transfer {
        response,
        offset: 0,
        etag,
    })
}

fn validate_resume(
    headers: &HeaderMap,
    offset: u64,
    size: u64,
    etag: &str,
) -> Result<(), DownloadError> {
    validate_representation(headers, size - offset)?;
    let received = singleton(headers, ETAG)?.and_then(|value| value.to_str().ok());
    if received != Some(etag) {
        return Err(DownloadError::Protocol("download validator changed"));
    }
    let received = singleton(headers, CONTENT_RANGE)?
        .and_then(|value| value.to_str().ok())
        .and_then(content_range);
    if received != Some((offset, size - 1, size)) {
        return Err(DownloadError::Protocol("download response range mismatch"));
    }
    Ok(())
}

fn validate_representation(headers: &HeaderMap, expected: u64) -> Result<(), DownloadError> {
    if singleton(headers, CONTENT_ENCODING)?
        .is_some_and(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(DownloadError::Protocol("unexpected download encoding"));
    }
    if singleton(headers, CONTENT_LENGTH)?
        .is_some_and(|value| value.to_str().ok().and_then(decimal) != Some(expected))
    {
        return Err(DownloadError::Protocol("download response length mismatch"));
    }
    Ok(())
}

fn singleton(headers: &HeaderMap, name: HeaderName) -> Result<Option<&HeaderValue>, DownloadError> {
    let values = headers.get_all(name);
    let mut entries = values.iter();
    let first = entries.next();
    if entries.next().is_some() {
        return Err(DownloadError::Protocol(
            "duplicate download response header",
        ));
    }
    Ok(first)
}

fn content_range(value: &str) -> Option<(u64, u64, u64)> {
    let (unit, expression) = value.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, size) = expression.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    Some((decimal(first)?, decimal(last)?, decimal(size)?))
}

fn decimal(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

pub(super) fn strong_etag(value: &str) -> bool {
    value.len() <= MAX_ETAG_BYTES
        && value
            .strip_prefix('"')
            .and_then(|inside| inside.strip_suffix('"'))
            .is_some_and(|inside| {
                inside
                    .bytes()
                    .all(|byte| byte == b'!' || (b'#'..=b'~').contains(&byte))
            })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditional_append_requires_the_complete_remainder_and_same_validator() {
        let mut headers = HeaderMap::new();
        headers.insert(ETAG, HeaderValue::from_static("\"version\""));
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("7"));
        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 3-9/10"));
        assert!(validate_resume(&headers, 3, 10, "\"version\"").is_ok());

        for range in [
            "bytes 2-8/10",
            "bytes 3-8/10",
            "bytes 3-9/*",
            "bytes 3-9/11",
            "bytes +3-9/10",
        ] {
            headers.insert(CONTENT_RANGE, HeaderValue::from_static(range));
            assert!(validate_resume(&headers, 3, 10, "\"version\"").is_err());
        }
        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 3-9/10"));
        headers.insert(ETAG, HeaderValue::from_static("W/\"version\""));
        assert!(validate_resume(&headers, 3, 10, "\"version\"").is_err());
        headers.insert(ETAG, HeaderValue::from_static("\"version\""));
        headers.append(ETAG, HeaderValue::from_static("\"different\""));
        assert!(validate_resume(&headers, 3, 10, "\"version\"").is_err());
    }

    #[test]
    fn weak_or_unbounded_validators_never_authorize_ranges() {
        assert!(strong_etag("\"version\""));
        assert!(strong_etag("\"\""));
        assert!(strong_etag("\"a!#$%&'()*+,-./:;<=>?@[\\]^_`{|}~\""));
        for value in [
            "version",
            "W/\"version\"",
            "\"space enclosed\"",
            "\"two\",\"values\"",
            "\"will\nwrap\"",
            "\"will\twrap\"",
        ] {
            assert!(!strong_etag(value), "{value:?}");
        }
        assert!(!strong_etag(&format!("\"{}\"", "a".repeat(MAX_ETAG_BYTES))));
    }

    #[test]
    fn redirects_preserve_transport_constraints() {
        let https = Url::parse("https://models.example/path?token=origin-secret").unwrap();
        let http = Url::parse("http://127.0.0.1:8123/artifact?fixture=true").unwrap();
        let can_follow = |origin, next| allowed_redirect(origin, &Url::parse(next).unwrap(), false);
        assert!(can_follow(&https, "https://cdn.example/download"));
        assert!(can_follow(&http, "http://127.0.0.1:8123/download"));
        assert!(!can_follow(&https, "http://cdn.example/download"));
        assert!(!can_follow(
            &https,
            "https://alice:secret@cdn.example/download"
        ));
        assert!(!can_follow(&https, "https://cdn.example/download#fragment"));
        assert!(!can_follow(&http, "http://127.0.0.1:8124/download"));
        assert!(!can_follow(&http, "https://127.0.0.1:8123/download"));
        // Only tests may stand a second loopback origin in for a CDN host.
        let loopback = |next| allowed_redirect(&http, &Url::parse(next).unwrap(), true);
        assert!(loopback("http://localhost:8124/download"));
        assert!(!loopback("http://cdn.example/download"));
        assert!(!loopback("https://127.0.0.1:8123/download"));
    }

    #[tokio::test]
    async fn waiting_for_headers_can_be_cancelled() {
        use std::time::Duration;
        use tokio::{
            io::{AsyncBufReadExt, BufReader},
            net::TcpListener,
            sync::oneshot,
            time::timeout,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        let artifact = Artifact::new("file", &url, 16, &"a".repeat(64)).unwrap();
        let options = DownloadOptions {
            read_timeout: Duration::from_secs(30),
            ..DownloadOptions::default()
        };
        let client = client(&options, &Network::system()).unwrap();
        let cancel = CancellationToken::new();
        let (received, waiting) = oneshot::channel();
        let (finished, hold) = oneshot::channel();
        let server = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("GET /file "));
            received.send(()).unwrap();
            // Hold the request open without sending response headers.
            hold.await.unwrap();
            drop(reader);
        };
        let abort = async {
            waiting.await.unwrap();
            cancel.cancel();
        };
        let download = async {
            let result = transfer(&client, &artifact, None, &cancel, &mut None).await;
            finished.send(()).unwrap();
            result
        };
        let (result, _, _) = timeout(Duration::from_secs(5), async {
            tokio::join!(download, server, abort)
        })
        .await
        .expect("waiting for response headers ignored cancellation");
        assert!(matches!(result, Err(DownloadError::Cancelled)));
    }
}
