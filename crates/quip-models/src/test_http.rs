//! A scripted loopback HTTP/1.1 server for tests. Each connection carries one
//! request; the handler decides the answer from the request and every request
//! is recorded, so tests can assert on what a client sent.
//!
//! Other crates' tests reach it through the `test-fixtures` feature.

// Some helpers serve only the Pirate Face tests behind the `mirror` feature.
#![cfg_attr(not(feature = "mirror"), allow(dead_code))]

#[cfg(test)]
use std::{
    io::{Read as _, Write as _},
    net::TcpListener as StdListener,
    thread,
};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
};

/// Reserve a loopback port without listening. Dropping a listener before
/// the request lets a parallel fixture claim the port and answer it.
#[cfg(test)]
pub(crate) fn refusing_socket() -> tokio::net::TcpSocket {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
    socket
}

#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    /// Path and query.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }

    pub fn query(&self, name: &str) -> Option<String> {
        let (_, query) = self.target.split_once('?')?;
        reqwest::Url::parse(&format!("http://fixture/?{query}"))
            .ok()?
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    /// The `Host` header without its port.
    pub fn host(&self) -> &str {
        let host = self.header("host").unwrap_or_default();
        host.rsplit_once(':').map_or(host, |(name, _)| name)
    }
}

/// How a reply marks the end of its body.
#[derive(Clone, Copy)]
pub enum Framing {
    /// `Content-Length` equals the body.
    Exact,
    /// `Content-Length` declares more than the body, then the connection closes.
    Truncated(usize),
    /// No `Content-Length`; the body ends when the connection closes.
    CloseDelimited,
}

pub enum Action {
    Reply {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        framing: Framing,
    },
    /// Read the request and never answer.
    Hang,
    /// Close the connection without answering.
    Close,
}

impl Action {
    pub fn status(status: u16) -> Self {
        Self::Reply {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            framing: Framing::Exact,
        }
    }

    pub fn bytes(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self::Reply {
            status,
            headers: vec![("Content-Type".into(), content_type.into())],
            body: body.into(),
            framing: Framing::Exact,
        }
    }

    pub fn json(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self::bytes(status, "application/json", body)
    }

    pub fn html(status: u16) -> Self {
        Self::bytes(
            status,
            "text/html; charset=utf-8",
            "<!doctype html><title>Checking your browser</title>",
        )
    }

    pub fn redirect(location: &str) -> Self {
        Self::Reply {
            status: 302,
            headers: vec![("Location".into(), location.into())],
            body: Vec::new(),
            framing: Framing::Exact,
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        if let Self::Reply { headers, .. } = &mut self {
            headers.push((name.into(), value.into()));
        }
        self
    }

    pub fn framing(mut self, chosen: Framing) -> Self {
        if let Self::Reply { framing, .. } = &mut self {
            *framing = chosen;
        }
        self
    }
}

type Handler = dyn Fn(&Recorded) -> Action + Send + Sync;

pub struct Server {
    pub addr: SocketAddr,
    requests: Arc<Mutex<Vec<Recorded>>>,
    task: JoinHandle<()>,
}

impl Server {
    pub async fn start(handler: impl Fn(&Recorded) -> Action + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fixture");
        let addr = listener.local_addr().expect("fixture address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let recorded = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (handler, recorded) = (Arc::clone(&handler), Arc::clone(&recorded));
                connections.spawn(serve(stream, handler, recorded));
                while connections.try_join_next().is_some() {}
            }
        });
        Self {
            addr,
            requests,
            task,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// The same server under the name `localhost`, a second host for tests.
    pub fn localhost_url(&self, path: &str) -> String {
        format!("http://localhost:{}{path}", self.addr.port())
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().expect("fixture requests").clone()
    }

    pub fn count(&self, matches: impl Fn(&Recorded) -> bool) -> usize {
        self.requests()
            .iter()
            .filter(|request| matches(request))
            .count()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(stream: TcpStream, handler: Arc<Handler>, recorded: Arc<Mutex<Vec<Recorded>>>) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).await.is_err() {
        return;
    }
    let request = Recorded {
        method,
        target,
        headers,
        body,
    };
    recorded
        .lock()
        .expect("fixture requests")
        .push(request.clone());
    let mut stream = reader.into_inner();
    match handler(&request) {
        Action::Close => {}
        Action::Hang => {
            let mut sink = [0; 64];
            // Hold the connection until the client gives up.
            while matches!(stream.read(&mut sink).await, Ok(count) if count > 0) {}
        }
        Action::Reply {
            status,
            headers,
            body,
            framing,
        } => {
            let mut head = format!("HTTP/1.1 {status} Fixture\r\nConnection: close\r\n");
            match framing {
                Framing::Exact => head.push_str(&format!("Content-Length: {}\r\n", body.len())),
                Framing::Truncated(length) => {
                    head.push_str(&format!("Content-Length: {length}\r\n"));
                }
                Framing::CloseDelimited => {}
            }
            for (name, value) in headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            head.push_str("\r\n");
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body).await;
            let _ = stream.flush().await;
            if matches!(framing, Framing::Truncated(_)) {
                // Let the client read the prefix before the reset.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let _ = stream.shutdown().await;
        }
    }
}

/// A loopback HTTPS listener whose certificate no client trusts. Counts the
/// connections whose handshake it attempted.
#[cfg(test)]
pub(crate) struct UntrustedTls {
    pub addr: SocketAddr,
    connections: Arc<Mutex<usize>>,
    /// Why each handshake ended, as the server saw it.
    errors: Arc<Mutex<Vec<String>>>,
}

#[cfg(test)]
impl UntrustedTls {
    pub(crate) fn start() -> Self {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

        let certificate = CertificateDer::from(
            include_bytes!("../tests/fixtures/tls/untrusted-127.0.0.1.crt.der").to_vec(),
        );
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            include_bytes!("../tests/fixtures/tls/untrusted-127.0.0.1.key.der").to_vec(),
        ));
        // The provider reqwest already links for Quip's model client.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .expect("protocol versions")
                .with_no_client_auth()
                .with_single_cert(vec![certificate], key)
                .expect("fixture certificate"),
        );
        let listener = StdListener::bind("127.0.0.1:0").expect("bind TLS fixture");
        let addr = listener.local_addr().expect("TLS fixture address");
        let connections = Arc::new(Mutex::new(0));
        let errors = Arc::new(Mutex::new(Vec::new()));
        let counted = Arc::clone(&connections);
        let recorded = Arc::clone(&errors);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    return;
                };
                *counted.lock().expect("TLS connections") += 1;
                let config = Arc::clone(&config);
                let recorded = Arc::clone(&recorded);
                thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let Ok(mut connection) = rustls::ServerConnection::new(config) else {
                        return;
                    };
                    let mut tls = rustls::Stream::new(&mut connection, &mut stream);
                    let mut buffer = [0; 64];
                    if let Err(error) = tls.read(&mut buffer) {
                        recorded.lock().expect("TLS errors").push(error.to_string());
                    }
                    let _ = tls.flush();
                });
            }
        });
        Self {
            addr,
            connections,
            errors,
        }
    }

    pub(crate) fn connections(&self) -> usize {
        *self.connections.lock().expect("TLS connections")
    }

    /// The handshake errors the server saw, such as the alert a client sends
    /// when it rejects the certificate.
    #[cfg_attr(not(feature = "mirror"), allow(dead_code))]
    pub(crate) fn errors(&self) -> Vec<String> {
        self.errors.lock().expect("TLS errors").clone()
    }
}
