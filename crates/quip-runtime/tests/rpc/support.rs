//! The harness the session RPC tests share: a daemon in this process, the
//! host's stdin and stdout as in-memory pipes, and a local fake model
//! endpoint. The `rpc` and `rpc_extensions` test targets both include it,
//! and each uses part of it.

use quip_runtime::{
    Client, EnvironmentStore, ExecutionConfig, RuntimeError, RuntimePaths, ServeOptions,
    chat_setup::PreparedSetup,
    rpc::{RpcExit, RpcOptions, RpcSelection, RpcSignal, RpcStartError, RpcTuning, serve_rpc},
};
use quip_types::*;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    future::Future,
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};

pub(crate) async fn bounded<T>(future: impl Future<Output = T>) -> T {
    timeout(Duration::from_secs(10), future)
        .await
        .expect("fixture operation must complete without an unbounded wait")
}

pub(crate) struct Fixture {
    _directory: tempfile::TempDir,
    pub(crate) paths: RuntimePaths,
    pub(crate) cwd: PathBuf,
    pub(crate) home: PathBuf,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        // A short root under /tmp fits macOS's Unix socket path limit.
        let directory = tempfile::Builder::new()
            .prefix("quip-rpc-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let paths = RuntimePaths::new(
            directory.path().join("state"),
            directory.path().join("config"),
        )
        .unwrap();
        let cwd = directory.path().join("project");
        let home = directory.path().join("home");
        for path in [&paths.state, &paths.config, &cwd, &home] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        Self {
            _directory: directory,
            paths,
            cwd: fs::canonicalize(cwd).unwrap(),
            home,
        }
    }

    /// A daemon routing the model `fixture-qwen` to `endpoint`, closing
    /// clients idle for `client_idle_limit` when given.
    pub(crate) async fn start(
        &self,
        endpoint: &str,
        client_idle_limit: Option<Duration>,
    ) -> (Daemon, Client) {
        self.start_with_retry(
            endpoint,
            client_idle_limit,
            quip_runtime::RetryPolicy::DISABLED,
        )
        .await
    }

    pub(crate) async fn start_with_retry(
        &self,
        endpoint: &str,
        client_idle_limit: Option<Duration>,
        retry: quip_runtime::RetryPolicy,
    ) -> (Daemon, Client) {
        self.start_configured(endpoint, client_idle_limit, retry, None)
            .await
    }

    pub(crate) async fn start_configured(
        &self,
        endpoint: &str,
        client_idle_limit: Option<Duration>,
        retry: quip_runtime::RetryPolicy,
        settings: Option<quip_runtime::SettingsBaseline>,
    ) -> (Daemon, Client) {
        let mut config = ExecutionConfig::qwen(
            endpoint,
            "fixture-qwen",
            // The fake model never calls a tool, so the helper never runs.
            std::env::current_exe().unwrap(),
            65_536,
            4096,
        )
        .unwrap();
        config.retry = retry;
        let options = ServeOptions {
            execution: Some(config),
            client_idle_limit,
            settings,
            ..ServeOptions::default()
        };
        let (shutdown, receiver) = oneshot::channel();
        let paths = self.paths.clone();
        let task = tokio::spawn(async move {
            let shutdown = async {
                let _ = receiver.await;
            };
            quip_runtime::serve_with_options(paths, options, shutdown).await
        });
        let mut daemon = Daemon {
            shutdown: Some(shutdown),
            task: Some(task),
        };
        let client = bounded(async {
            loop {
                match Client::connect(&self.paths).await {
                    Ok(client) => break client,
                    Err(RuntimeError::Io(error))
                        if matches!(
                            error.kind(),
                            ErrorKind::NotFound | ErrorKind::ConnectionRefused
                        ) => {}
                    Err(error) => panic!("could not connect to fixture daemon: {error}"),
                }
                if daemon.task.as_ref().unwrap().is_finished() {
                    panic!(
                        "fixture daemon exited before accepting clients: {:?}",
                        daemon.task.take().unwrap().await
                    );
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        (daemon, client)
    }

    /// A saved chat in the project directory. Its captured environment has
    /// the fixture's directory as its home, so its resources come from the
    /// fixture only, never from the developer's home.
    pub(crate) async fn session(&self, client: &mut Client, name: &str) -> Session {
        let environment = EnvironmentStore::open(&self.paths.state)
            .unwrap()
            .save([
                (OsString::from("HOME"), self.home.clone().into_os_string()),
                (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            ])
            .unwrap();
        let response = ask(
            client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: self.cwd.to_str().unwrap().into(),
                name: name.into(),
                environment: Some(environment),
                tools: None,
            }))),
        )
        .await;
        let ServerResult::Command(outcome) = response else {
            panic!("expected a receipt, got {response:?}");
        };
        let CommandResult::Session(session) = outcome.result else {
            panic!("expected a chat");
        };
        session
    }

    pub(crate) fn options(
        &self,
        selection: RpcSelection,
        setup: PreparedSetup,
        tuning: RpcTuning,
    ) -> RpcOptions {
        RpcOptions {
            settings: None,
            selection,
            setup,
            cwd: self.cwd.clone(),
            tuning,
        }
    }

    /// Starts the RPC with a stdout pipe of `stdout_bytes`, returning the
    /// host's ends and the `rpc_ready` record.
    pub(crate) async fn rpc(&self, options: RpcOptions, stdout_bytes: usize) -> (Host, Value) {
        let (stdin, rpc_stdin) = tokio::io::duplex(1024 * 1024);
        let (rpc_stdout, stdout) = tokio::io::duplex(stdout_bytes);
        let (signals, receiver) = mpsc::channel(4);
        let paths = self.paths.clone();
        let task = tokio::spawn(async move {
            serve_rpc(&paths, options, rpc_stdin, rpc_stdout, receiver).await
        });
        let mut host = Host {
            stdin: Some(stdin),
            stdout: BufReader::new(stdout).lines(),
            signals,
            task,
        };
        let ready = host.next().await;
        (host, ready)
    }
}

pub(crate) struct Daemon {
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<quip_runtime::Result<()>>>,
}

impl Daemon {
    pub(crate) async fn stop(mut self) {
        self.shutdown.take().unwrap().send(()).unwrap();
        bounded(self.task.as_mut().unwrap()).await.unwrap().unwrap();
        self.task.take();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// The host side of one RPC process.
pub(crate) struct Host {
    pub(crate) stdin: Option<DuplexStream>,
    pub(crate) stdout: Lines<BufReader<DuplexStream>>,
    pub(crate) signals: mpsc::Sender<RpcSignal>,
    pub(crate) task: JoinHandle<Result<RpcExit, RpcStartError>>,
}

impl Host {
    pub(crate) async fn send_line(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        bounded(stdin.write_all(format!("{line}\n").as_bytes()))
            .await
            .unwrap();
    }

    /// Writes all the records in one write, so the process reads them
    /// together.
    pub(crate) async fn send_all(&mut self, records: &[Value]) {
        let text: String = records.iter().map(|record| format!("{record}\n")).collect();
        let stdin = self.stdin.as_mut().expect("stdin is open");
        bounded(stdin.write_all(text.as_bytes())).await.unwrap();
    }

    pub(crate) async fn next(&mut self) -> Value {
        let line = bounded(self.stdout.next_line())
            .await
            .unwrap()
            .expect("stdout ended early");
        serde_json::from_str(&line).unwrap_or_else(|error| panic!("{error}: {line}"))
    }

    /// The next `count` records, keyed by `id`; records without one are
    /// keyed by the empty string.
    pub(crate) async fn responses(&mut self, count: usize) -> HashMap<String, Vec<Value>> {
        let mut responses: HashMap<String, Vec<Value>> = HashMap::new();
        for _ in 0..count {
            let record = self.next().await;
            assert_eq!(record["type"], "response", "{record}");
            let id = record["id"].as_str().unwrap_or_default().to_owned();
            responses.entry(id).or_default().push(record);
        }
        responses
    }

    /// Sends one command and returns its response.
    pub(crate) async fn call(&mut self, command: Value) -> Value {
        let id = command["id"]
            .as_str()
            .expect("calls carry an id")
            .to_owned();
        self.send_all(std::slice::from_ref(&command)).await;
        let response = self.next().await;
        assert_eq!(response["id"], id.as_str(), "{response}");
        response
    }

    /// Sends one command and returns its response and the other records
    /// written before it.
    pub(crate) async fn call_among_events(&mut self, command: Value) -> (Value, Vec<Value>) {
        let id = command["id"].clone();
        assert!(id.is_string(), "calls carry an id");
        self.send_all(std::slice::from_ref(&command)).await;
        let mut others = Vec::new();
        loop {
            let record = self.next().await;
            if record["type"] == "response" && record["id"] == id {
                return (record, others);
            }
            others.push(record);
        }
    }

    /// Forwards a signal and returns how the process ended, after its
    /// stdout.
    pub(crate) async fn signal(mut self, signal: RpcSignal) -> RpcExit {
        self.signals.send(signal).await.unwrap();
        let rest = bounded(self.stdout.next_line()).await.unwrap();
        assert_eq!(rest, None, "unexpected record after the signal");
        bounded(self.task).await.unwrap().unwrap()
    }

    /// Closes stdin and returns how the process ended, after its stdout.
    pub(crate) async fn close(mut self) -> RpcExit {
        drop(self.stdin.take());
        let rest = bounded(self.stdout.next_line()).await.unwrap();
        assert_eq!(rest, None, "unexpected record after stdin closed");
        bounded(self.task).await.unwrap().unwrap()
    }
}

pub(crate) fn data(response: &Value) -> &Value {
    assert_eq!(response["success"], true, "{response}");
    &response["data"]
}

pub(crate) fn failure<'a>(response: &'a Value, code: &str) -> &'a str {
    assert_eq!(response["success"], false, "{response}");
    assert_eq!(response["code"], code, "{response}");
    response["error"].as_str().unwrap()
}

/// An ID like the ones hosts generate.
pub(crate) fn random_id() -> String {
    CommandId::new().to_string()
}

pub(crate) async fn ask(client: &mut Client, action: ClientAction) -> ServerResult {
    bounded(client.request(action)).await.unwrap()
}

pub(crate) async fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    (listener, endpoint)
}

/// Accepts one chat completions request and returns its stream.
pub(crate) async fn request(listener: &TcpListener) -> TcpStream {
    requested(listener).await.0
}

/// Accepts one chat completions request and returns its stream and body.
pub(crate) async fn requested(listener: &TcpListener) -> (TcpStream, Value) {
    let (stream, _) = bounded(listener.accept()).await.unwrap();
    let mut stream = BufReader::new(stream);
    let mut length = None;
    loop {
        let mut line = String::new();
        let size = bounded(stream.read_line(&mut line)).await.unwrap();
        assert!(size > 0, "request headers ended early");
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.expect("requests have a length")];
    bounded(stream.read_exact(&mut body)).await.unwrap();
    (stream.into_inner(), serde_json::from_slice(&body).unwrap())
}

/// Answers a request with one streamed text reply.
pub(crate) async fn reply(stream: &mut TcpStream, text: &str) {
    let body = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]})
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    bounded(stream.write_all(response.as_bytes()))
        .await
        .unwrap();
    bounded(stream.shutdown()).await.unwrap();
}
