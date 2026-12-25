//! Synthetic TLS fixture for one authenticated, read-only operation.
//! No client pool, proxy, redirect handling, request retries or logging.

use super::{Completion, LiveClaim, Outcome, Repository, Use};
use rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
use serde::Deserialize;
use std::{future::poll_fn, io, net::IpAddr, pin::Pin, sync::Arc, task::Poll, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite},
    time::Instant,
};
use tokio_rustls::TlsConnector;
use zeroize::Zeroizing;

const HOST: &str = "api.github.com";
const MAX_RESPONSE: usize = 256 * 1024;
const MAX_HEADERS: usize = 32 * 1024;
pub(super) const DEADLINE: Duration = Duration::from_secs(15);

fn allowed(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !v.is_private()
                && !v.is_loopback()
                && !v.is_link_local()
                && !v.is_documentation()
                && a != 0
                && a < 224
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 198 && matches!(b, 18 | 19))
                && !(a == 192 && (b == 0 || (b == 88 && c == 99)))
        }
        IpAddr::V6(v) => {
            // Restrict to native global unicast. Exclude transition, special
            // assignment and documentation ranges inside that allocation.
            let [a, b, ..] = v.segments();
            (0x2000..=0x3fff).contains(&a)
                && a != 0x2002
                && !(a == 0x2001 && (b <= 0x01ff || b == 0x0db8))
                && !(a == 0x3fff && b <= 0x0fff)
        }
    }
}

pub(super) fn token(bytes: &[u8]) -> bool {
    (1..=4096).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(b))
}

pub(super) enum Destination {
    Fixture {
        stream: tokio::io::DuplexStream,
        trust: bool,
        wrong_name: bool,
    },
}

pub(super) async fn check(
    operation: Use,
    destination: Destination,
    live: impl LiveClaim,
) -> Completion {
    let approval = &operation.approval;
    let repo = &approval.request.repository;
    if !token(operation.value.as_bytes()) || Repository::new(repo.owner(), repo.name()).is_err() {
        return Completion::unclaimed(Outcome::Refused);
    }
    let deadline = Instant::now() + DEADLINE;
    let handshake = match destination {
        Destination::Fixture {
            stream,
            trust,
            wrong_name,
        } => fixture(stream, trust, wrong_name),
    };
    let mut stream = tokio::select! {
        biased;
        () = approval.interrupted() => return Completion::unclaimed(Outcome::Refused),
        connected = tokio::time::timeout_at(deadline, handshake) => match connected {
            Ok(Ok(stream)) => stream,
            _ => return Completion::unclaimed(Outcome::Unavailable),
        },
    };
    if Instant::now() >= deadline {
        return Completion::unclaimed(Outcome::Unavailable);
    }
    // No HTTP is possible until the attachment returns exactly this
    // invocation and a fresh correlation generated after TLS succeeds.
    let correlation = match tokio::time::timeout_at(deadline, approval.confirm(live)).await {
        Ok(Ok(correlation)) => correlation,
        Ok(Err(_)) => return Completion::unclaimed(Outcome::Refused),
        Err(_) => return Completion::unclaimed(Outcome::Unavailable),
    };
    let mut started = false;
    let result = tokio::select! {
        biased;
        () = approval.interrupted() => Outcome::Refused,
        () = tokio::time::sleep_until(deadline) => Outcome::Unavailable,
        outcome = exchange(&mut stream, repo, operation.value.as_bytes(),
            || approval.active() && Instant::now() < deadline, &mut started) => outcome,
    };
    let outcome = if !approval.active() {
        if started {
            Outcome::Uncertain
        } else {
            Outcome::Refused
        }
    } else if Instant::now() >= deadline {
        if started {
            Outcome::Uncertain
        } else {
            Outcome::Unavailable
        }
    } else {
        result
    };
    Completion {
        outcome,
        finish: Some(approval.finish(correlation, outcome)),
    }
}

async fn tls<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    roots: RootCertStore,
    provider: Arc<rustls::crypto::CryptoProvider>,
    host: &'static str,
) -> io::Result<tokio_rustls::client::TlsStream<S>> {
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| io::ErrorKind::Unsupported)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config.resumption = rustls::client::Resumption::disabled();
    let name = ServerName::try_from(host).map_err(|_| io::ErrorKind::InvalidInput)?;
    TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    repo: &Repository,
    value: &[u8],
    active: impl Fn() -> bool,
    started: &mut bool,
) -> Outcome {
    if !token(value) || Repository::new(repo.owner(), repo.name()).is_err() {
        return Outcome::Refused;
    }
    let headers = format!(
        "GET /repos/{}/{}/actions/runs?per_page=1 HTTP/1.1\r\nHost: {HOST}\r\nUser-Agent: Quip\r\nAccept: application/vnd.github+json\r\nAccept-Encoding: identity\r\nConnection: close\r\nAuthorization: Bearer ",
        repo.owner(),
        repo.name()
    );
    // Write directly from the zeroizing allocation. Do not put the
    // credential inside an ordinary formatted request or header value.
    for mut remaining in [headers.as_bytes(), value, b"\r\n\r\n"] {
        while !remaining.is_empty() {
            // A previously blocked write may wake before the expiry
            // timer. Check again before handing any bytes to TLS.
            let written = poll_fn(|cx| {
                if !active() {
                    return Poll::Ready(None);
                }
                *started = true;
                Pin::new(&mut *stream).poll_write(cx, remaining).map(Some)
            })
            .await;
            match written {
                None if !*started => return Outcome::Refused,
                None | Some(Ok(0) | Err(_)) => return Outcome::Uncertain,
                Some(Ok(n)) => remaining = &remaining[n..],
            }
        }
    }
    let flushed = poll_fn(|cx| {
        if !active() {
            return Poll::Ready(false);
        }
        Pin::new(&mut *stream)
            .poll_flush(cx)
            .map(|result| result.is_ok())
    })
    .await;
    if !flushed {
        return Outcome::Uncertain;
    }

    let mut raw = Zeroizing::new(vec![0; MAX_RESPONSE + 1].into_boxed_slice());
    let mut n = 0;
    // Connection: close. Only a clean EOF terminates the response.
    while active() {
        match stream.read(&mut raw[n..]).await {
            Ok(0) => {
                let outcome = parse(&raw[..n]).unwrap_or(Outcome::Uncertain);
                return if active() {
                    outcome
                } else {
                    Outcome::Uncertain
                };
            }
            Ok(read) if n + read <= MAX_RESPONSE => n += read,
            _ => return Outcome::Uncertain,
        }
    }
    Outcome::Uncertain
}

fn parse(bytes: &[u8]) -> Option<Outcome> {
    let mut fields = [httparse::EMPTY_HEADER; 96];
    let mut response = httparse::Response::new(&mut fields);
    let httparse::Status::Complete(end) = response.parse(bytes).ok()? else {
        return None;
    };
    if end > MAX_HEADERS || response.version != Some(1) {
        return None;
    }
    let code = response.code?;
    let mut length = None;
    let mut chunks = false;
    let mut json = false;
    for h in response.headers.iter() {
        if h.name.eq_ignore_ascii_case("content-length") {
            if length.is_some() || !h.value.iter().all(u8::is_ascii_digit) {
                return None;
            }
            length = Some(std::str::from_utf8(h.value).ok()?.parse::<usize>().ok()?);
        } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
            if chunks || !h.value.eq_ignore_ascii_case(b"chunked") {
                return None;
            }
            chunks = true;
        } else if code == 200 && h.name.eq_ignore_ascii_case("content-type") {
            let t = std::str::from_utf8(h.value).ok()?.split(';').next()?.trim();
            if json
                || !(t.eq_ignore_ascii_case("application/json")
                    || t.eq_ignore_ascii_case("application/vnd.github+json"))
            {
                return None;
            }
            json = true;
        } else if code == 200
            && (h.name.eq_ignore_ascii_case("content-encoding")
                || h.name.eq_ignore_ascii_case("location"))
        {
            return None;
        }
    }
    if code == 200 && !json {
        return None;
    }
    let body = &bytes[end..];
    let mut decoded;
    let data = match (length, chunks) {
        (Some(n), false) if n == body.len() => body,
        (None, true) => {
            decoded = Zeroizing::new(vec![0; body.len()].into_boxed_slice());
            let used = dechunk(body, &mut decoded)?;
            &decoded[..used]
        }
        (None, false) if code != 200 => body,
        _ => return None,
    };
    match code {
        200 => status(data),
        401 | 403 => Some(Outcome::Refused),
        _ => Some(Outcome::Unavailable),
    }
}

fn dechunk(mut remaining: &[u8], body: &mut [u8]) -> Option<usize> {
    let mut used = 0usize;
    loop {
        let end = remaining.iter().take(10).position(|b| *b == b'\r')?;
        let size = remaining.get(..end)?;
        if !size.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let n = usize::from_str_radix(std::str::from_utf8(size).ok()?, 16).ok()?;
        remaining = remaining[end..].strip_prefix(b"\r\n")?;
        if n == 0 {
            return (remaining == b"\r\n").then_some(used);
        }
        let part = remaining.get(..n)?;
        body.get_mut(used..used.checked_add(n)?)?
            .copy_from_slice(part);
        used += n;
        remaining = remaining[n..].strip_prefix(b"\r\n")?;
    }
}

fn status(data: &[u8]) -> Option<Outcome> {
    #[derive(Deserialize)]
    struct Runs<'a> {
        #[serde(borrow)]
        workflow_runs: Vec<Run<'a>>,
    }
    #[derive(Deserialize)]
    struct Run<'a> {
        status: &'a str,
        #[serde(borrow)]
        conclusion: Option<&'a str>,
    }
    let runs: Runs<'_> = serde_json::from_slice(data).ok()?;
    match runs.workflow_runs.as_slice() {
        [] => Some(Outcome::NoRuns),
        [run] => match (run.status, run.conclusion) {
            ("completed", Some("success")) => Some(Outcome::Passed),
            (
                "completed",
                Some("failure" | "timed_out" | "startup_failure" | "action_required"),
            ) => Some(Outcome::Failed),
            ("queued" | "in_progress" | "pending" | "waiting" | "requested", None) => {
                Some(Outcome::Running)
            }
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
async fn fixture(
    stream: tokio::io::DuplexStream,
    trust: bool,
    wrong_name: bool,
) -> io::Result<tokio_rustls::client::TlsStream<tokio::io::DuplexStream>> {
    let mut roots = RootCertStore::empty();
    if trust {
        let certificate = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/tls/fixture-ca.der"
        ));
        roots
            .add(rustls::pki_types::CertificateDer::from(
                certificate.as_slice(),
            ))
            .unwrap();
    }
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let name = if wrong_name { "wrong.invalid" } else { HOST };
    tls(stream, roots, Arc::new(provider), name).await
}

#[cfg(test)]
mod tests;
