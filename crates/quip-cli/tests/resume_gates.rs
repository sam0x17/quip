//! The offline resume gates (design §10.5, adopted default D-9): the real
//! `claude` and `codex` resume Quip's exports while talking only to fake
//! endpoints that this test serves.
//!
//! A gate runs when `QUIP_TEST_CLAUDE_BIN` or `QUIP_TEST_CODEX_BIN` names the
//! binary and skips otherwise. Everything happens in one temporary root:
//! `HOME`, `TMPDIR`, the `XDG_*` folders, `CLAUDE_CONFIG_DIR` and
//! `CODEX_HOME` all point inside it, keys are dummies, and no auth file
//! exists there. Quip's daemon and CLI run first, with the fake CLIs from
//! `fixtures/fake-cli`, to import synthetic sessions and export them. Then
//! this test binary runs itself again inside a sandbox (`sandbox-exec` on
//! macOS, `bwrap` on Linux) that allows loopback only and refuses
//! Unix-socket connects and writes outside the root (and, on macOS, lookups
//! of the keychain services). In there, [`gate_inner`] serves the fake Messages or Responses
//! endpoint, runs the real CLI against it and writes what it saw into the
//! root, where the outer test checks it. The real CLIs never run outside the
//! sandbox, and the private `codex app-server` speaks stdio only, so the
//! user's Codex daemon is never contacted.

use quip_external_session::{
    claude::{
        self,
        write::{
            AssistantBlock, Entry, Entrypoint, SessionHeader, SingleText, StopReason,
            ToolResultContent, UserBlock, derived_identity, render,
        },
    },
    fs::{Created, create_new},
};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, RecvTimeoutError, channel},
    },
    thread,
    time::{Duration, Instant},
};

const FAKE_CLAUDE: &str = include_str!("../../../fixtures/fake-cli/claude");
const FAKE_CODEX: &str = include_str!("../../../fixtures/fake-cli/codex");
const CLAUDE_GATE: &str = "QUIP_TEST_CLAUDE_BIN";
const CODEX_GATE: &str = "QUIP_TEST_CODEX_BIN";
/// Names the job file of a sandboxed run of [`gate_inner`].
const JOB: &str = "QUIP_GATE_JOB";
const CODEWORD: &str = "QUIP-GATE-CODEWORD-7F3A";
const REPLY: &str = "GATE-REPLY from the fake endpoint.";
const QUESTION: &str = "GATE-QUESTION What did we settle on?";
const DUMMY_KEY: &str = "quip-gate-dummy-key";
const KEY_VARIABLE: &str = "QUIP_GATE_RESPONSES_KEY";
const PROVIDER: &str = "quipgate";
const UNCONFIGURED: &str = "quip-gate-unconfigured";
/// The provider's `base_url` until the sandboxed run knows its port.
const PLACEHOLDER_URL: &str = "http://127.0.0.1:9/v1";
const CLI_LIMIT: Duration = Duration::from_secs(120);
/// macOS: the keychain's mach services that the sandbox refuses to look up,
/// besides every name under [`KEYCHAIN_PREFIX`]: the file keychains'
/// `securityd`, the security agent, and the helpers of the data-protection
/// keychain.
const KEYCHAIN_SERVICES: [&str; 9] = [
    "com.apple.SecurityServer",
    "com.apple.security.agent",
    "com.apple.security.agent.login",
    "com.apple.security.octagon",
    "com.apple.security.kcsharing",
    "com.apple.security.escrow-update",
    "com.apple.security.cloudkeychainproxy3",
    "com.apple.security.KeychainStasher",
    "com.apple.keychainsharingmessagingd",
];
/// `secd`'s data-protection keychain (`com.apple.securityd.xpc`,
/// `.general`, `.ckks`, …) and the system keychain's service.
const KEYCHAIN_PREFIX: &str = "com.apple.securityd";
/// Names the sandbox check looks up inside and outside the sandbox. The
/// first must exist outside it on every Mac.
const KEYCHAIN_PROBES: [&str; 4] = [
    "com.apple.SecurityServer",
    "com.apple.securityd.xpc",
    "com.apple.securityd.general",
    "com.apple.security.agent",
];
/// A service the sandbox leaves alone: it resolves inside, so a keychain
/// name that does not was refused, not lost to a lookup that cannot work.
const CONTROL_SERVICE: &str = "com.apple.trustd";
/// Looks up each argument in the bootstrap namespace (a lookup only; no
/// message is sent) and prints `port` or `none` for it.
const LOOKUP_SCRIPT: &str = r#"ObjC.import("Foundation");
function run(argv) {
  var server = $.NSMachBootstrapServer.sharedInstance;
  return argv.map(function (name) {
    return server.portForName(name).isNil() ? "none" : "port";
  }).join(" ");
}"#;

// ---------------------------------------------------------------------------
// The temporary root, Quip, and the sandbox

struct Root {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Root {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("quip-gate-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = std::fs::canonicalize(dir.path()).unwrap();
        for name in [
            "home",
            "tmp",
            "xdg/config",
            "xdg/cache",
            "xdg/data",
            "xdg/state",
            "xdg/runtime",
            "claude",
            "codex",
            "work",
            "bin",
            "capture",
        ] {
            std::fs::create_dir_all(path.join(name)).unwrap();
        }
        std::fs::set_permissions(
            path.join("xdg/runtime"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        Self { _dir: dir, path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    /// The only variables a process in a gate starts with, apart from
    /// `PATH`: every home and cache inside the root.
    fn environment(&self) -> Vec<(&'static str, PathBuf)> {
        vec![
            ("HOME", self.join("home")),
            ("TMPDIR", self.join("tmp")),
            ("XDG_CONFIG_HOME", self.join("xdg/config")),
            ("XDG_CACHE_HOME", self.join("xdg/cache")),
            ("XDG_DATA_HOME", self.join("xdg/data")),
            ("XDG_STATE_HOME", self.join("xdg/state")),
            ("XDG_RUNTIME_DIR", self.join("xdg/runtime")),
            ("CLAUDE_CONFIG_DIR", self.join("claude")),
            ("CODEX_HOME", self.join("codex")),
        ]
    }

    /// Fails if a credential file appeared anywhere in the root.
    fn assert_no_credentials(&self) {
        let mut pending = vec![self.path.clone()];
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(&directory).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name();
                assert!(
                    name != "auth.json" && name != ".credentials.json",
                    "a credential file exists at {}",
                    entry.path().display()
                );
                if entry.file_type().unwrap().is_dir() {
                    pending.push(entry.path());
                }
            }
        }
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A private Quip daemon in the root whose model endpoint is unreachable:
/// imports and exports never call a model.
struct Quip<'a> {
    root: &'a Root,
    _daemon: Daemon,
}

impl<'a> Quip<'a> {
    fn start(root: &'a Root) -> Self {
        for (name, script) in [("claude", FAKE_CLAUDE), ("codex", FAKE_CODEX)] {
            let path = root.join("bin").join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut daemon = Command::new(env!("CARGO_BIN_EXE_quip"));
        Self::environment(root, &mut daemon, &Self::search_path(root));
        let mut daemon = Daemon(
            daemon
                .args([
                    "daemon",
                    "run",
                    "--endpoint",
                    "http://127.0.0.1:1/v1/chat/completions",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let socket = root.join("state/daemon.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&socket).is_err() {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "daemon exited before binding"
            );
            assert!(Instant::now() < deadline, "daemon socket did not appear");
            thread::sleep(Duration::from_millis(20));
        }
        Self {
            root,
            _daemon: daemon,
        }
    }

    /// The fake CLIs first: Quip asks them for versions and the Codex
    /// catalog, and the real ones never run outside the sandbox.
    fn search_path(root: &Root) -> String {
        format!("{}:/usr/bin:/bin", root.join("bin").display())
    }

    fn environment(root: &Root, command: &mut Command, path: &str) {
        command
            .current_dir(root.join("work"))
            .env_clear()
            .envs(root.environment())
            .env("PWD", root.join("work"))
            .env("PATH", path)
            .env("QUIP_HOME", root.join("state"))
            .env("QUIP_CONFIG_HOME", root.join("config"))
            .env("FAKE_CLI_LOG", root.join("cli.log"))
            .stdin(Stdio::null());
    }

    fn install_companion(&self, target: &str) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        Self::environment(self.root, &mut command, &Self::search_path(self.root));
        let output = command
            .args(["skills", "companion", "install", target])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let name = format!("import-quip-to-{target}");
        let path = self
            .root
            .join(target)
            .join("skills")
            .join(name)
            .join("SKILL.md");
        assert!(path.is_file());
    }

    fn json_with_path(&self, arguments: &[&str], path: &str) -> Value {
        let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
        Self::environment(self.root, &mut command, path);
        let output = command.args(arguments).output().unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn json(&self, arguments: &[&str]) -> Value {
        self.json_with_path(arguments, &Self::search_path(self.root))
    }

    /// Imports a synthetic Claude Code session recorded in the work folder
    /// and returns the new chat's id.
    fn import(&self, session: &str, messages: &[Value]) -> String {
        let work = self.root.join("work");
        let directory = self
            .root
            .join("claude/projects")
            .join(claude::slug(&work).unwrap());
        std::fs::create_dir_all(&directory).unwrap();
        let mut text = String::new();
        for (index, message) in messages.iter().enumerate() {
            let line = json!({
                "type": message["role"],
                "uuid": format!("00000000-0000-4000-8000-{:012}", index + 1),
                "parentUuid": (index > 0).then(|| format!("00000000-0000-4000-8000-{index:012}")),
                "sessionId": session,
                "cwd": work,
                "timestamp": format!("2026-12-01T10:{index:02}:00.000Z"),
                "message": message,
            });
            text.push_str(&line.to_string());
            text.push('\n');
        }
        std::fs::write(directory.join(format!("{session}.jsonl")), text).unwrap();
        let imported = self.json(&[
            "session",
            "import",
            "--from",
            "claude",
            "--session-id",
            session,
            "--yes",
            "--json",
        ]);
        assert_eq!(imported["applied"], true, "{imported}");
        imported["chat_id"].as_str().unwrap().to_owned()
    }

    fn export(&self, chat: &str, to: &str, extra: &[&str]) -> Value {
        self.export_with_path(chat, to, extra, &Self::search_path(self.root))
    }

    fn export_with_path(&self, chat: &str, to: &str, extra: &[&str], path: &str) -> Value {
        let mut arguments = vec!["session", "export", chat, "--to", to, "--yes", "--json"];
        arguments.extend_from_slice(extra);
        let exported = self.json_with_path(&arguments, path);
        assert_eq!(exported["written"], true, "{exported}");
        exported
    }
}

enum Sandbox {
    SandboxExec,
    Bwrap(PathBuf),
}

/// The sandbox this platform offers, if it works here.
fn sandbox() -> Option<Sandbox> {
    if cfg!(target_os = "macos") {
        return Path::new("/usr/bin/sandbox-exec")
            .is_file()
            .then_some(Sandbox::SandboxExec);
    }
    let paths = std::env::var_os("PATH")?;
    let bwrap = std::env::split_paths(&paths)
        .map(|directory| directory.join("bwrap"))
        .find(|path| path.is_file())?;
    // Unprivileged user namespaces can be turned off.
    let works = Command::new(&bwrap)
        .args([
            "--unshare-all",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "true",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    works.then_some(Sandbox::Bwrap(bwrap))
}

/// The binary a gate runs, or `None` when its variable is unset.
fn gate_binary(variable: &str) -> Option<PathBuf> {
    let Some(value) = std::env::var_os(variable).filter(|value| !value.is_empty()) else {
        eprintln!("{variable} is not set: gate skipped");
        return None;
    };
    let binary = std::fs::canonicalize(&value)
        .unwrap_or_else(|error| panic!("{variable}={}: {error}", value.to_string_lossy()));
    assert!(
        sandbox().is_some(),
        "{variable} is set, but neither sandbox-exec (macOS) nor a working bwrap (Linux) \
         is available, and the gate never runs a real CLI unsandboxed"
    );
    Some(binary)
}

/// Loopback only; Unix sockets and writes inside `root` only (and `/dev`);
/// no keychain service ([`KEYCHAIN_SERVICES`], [`KEYCHAIN_PREFIX`]).
fn sandbox_profile(root: &Path) -> String {
    let root = root.to_str().unwrap();
    assert!(!root.contains('"') && !root.contains('\\'));
    let keychain: String = KEYCHAIN_SERVICES
        .iter()
        .map(|name| format!("\n  (global-name \"{name}\")"))
        .collect();
    format!(
        r#"(version 1)
(allow default)
(deny network*)
(allow network-bind network-inbound (local ip "localhost:*"))
(allow network-outbound (remote ip "localhost:*"))
(allow network-bind (local unix-socket (subpath "{root}")))
(allow network-outbound (remote unix-socket (subpath "{root}")))
(deny file-write* (require-all (require-not (subpath "{root}")) (require-not (subpath "/dev"))))
(deny mach-lookup
  (global-name-prefix "{KEYCHAIN_PREFIX}"){keychain})
"#
    )
}

/// macOS: whether each of `names` resolves in the bootstrap namespace of a
/// process `configure` sets up, as `{name: bool}`, or the error text.
fn mach_lookups(names: &[&str], configure: impl FnOnce(&mut Command)) -> Value {
    let mut command = Command::new("/usr/bin/osascript");
    command
        .args(["-l", "JavaScript", "-e", LOOKUP_SCRIPT])
        .args(names)
        .stdin(Stdio::null());
    configure(&mut command);
    let output = match command.output() {
        Ok(output) => output,
        Err(error) => return json!(format!("osascript: {error}")),
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let found: Vec<&str> = text.split_whitespace().collect();
    if !output.status.success() || found.len() != names.len() {
        return json!(format!(
            "osascript failed: {}{text}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    names
        .iter()
        .zip(found)
        .map(|(name, found)| ((*name).to_owned(), json!(found == "port")))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// The names to look up in the sandbox check: the keychain probes, then the
/// control.
fn lookup_names() -> Vec<&'static str> {
    let mut names = KEYCHAIN_PROBES.to_vec();
    names.push(CONTROL_SERVICE);
    names
}

/// A new network namespace (loopback only), the system folders read-only,
/// an empty `/tmp`, and the root and `readable` folders bound back in.
fn bwrap_arguments(root: &Path, readable: &[PathBuf]) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = [
        "--die-with-parent",
        "--new-session",
        "--unshare-all",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
    ]
    .map(OsString::from)
    .to_vec();
    for system in [
        "/usr", "/etc", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32", "/nix",
    ] {
        let path = Path::new(system);
        if let Ok(target) = std::fs::read_link(path) {
            arguments.extend(["--symlink".into(), target.into_os_string(), system.into()]);
        } else if path.is_dir() {
            arguments.extend(["--ro-bind".into(), system.into(), system.into()]);
        }
    }
    for directory in readable {
        arguments.extend([
            "--ro-bind".into(),
            directory.clone().into_os_string(),
            directory.clone().into_os_string(),
        ]);
    }
    arguments.extend([
        "--bind".into(),
        root.as_os_str().to_owned(),
        root.as_os_str().to_owned(),
    ]);
    arguments
}

/// The folders a sandboxed run reads besides the system: this test binary's
/// and the gate binary's (with its package when it sits in a `bin` folder).
fn readable_folders(binary: Option<&Path>) -> Vec<PathBuf> {
    let mut folders = vec![
        std::env::current_exe()
            .unwrap()
            .canonicalize()
            .unwrap()
            .parent()
            .unwrap()
            .to_owned(),
    ];
    if let Some(folder) = binary.and_then(Path::parent) {
        folders.push(match folder.file_name() {
            Some(name) if name == "bin" => folder.parent().unwrap_or(folder).to_owned(),
            _ => folder.to_owned(),
        });
    }
    folders
}

/// Runs `job` through [`gate_inner`] in the sandbox and returns what it
/// captured.
fn run_sandboxed(root: &Root, job: Value, binary: Option<&Path>) -> Value {
    let kind = job["kind"].as_str().unwrap().to_owned();
    let job_file = root.join("capture").join(format!("{kind}-job.json"));
    std::fs::write(&job_file, job.to_string()).unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut command = match sandbox().expect("no sandbox is available") {
        Sandbox::SandboxExec => {
            let mut command = Command::new("/usr/bin/sandbox-exec");
            command.arg("-p").arg(sandbox_profile(&root.path)).arg(&exe);
            command
        }
        Sandbox::Bwrap(bwrap) => {
            let mut command = Command::new(bwrap);
            command
                .args(bwrap_arguments(&root.path, &readable_folders(binary)))
                .arg(&exe);
            command
        }
    };
    let output = command
        .args([
            "--exact",
            "gate_inner",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .current_dir(root.join("work"))
        .env_clear()
        .envs(root.environment())
        .env("PATH", "/usr/bin:/bin")
        .env(JOB, &job_file)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success() && text.contains("1 passed"),
        "the sandboxed run failed: {text}"
    );
    let capture = root.join("capture").join(format!("{kind}.json"));
    serde_json::from_slice(&std::fs::read(&capture).unwrap()).unwrap()
}

/// The sandboxed half of every gate. Without a job it does nothing.
#[test]
fn gate_inner() {
    let Some(file) = std::env::var_os(JOB) else {
        return;
    };
    let job: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let root = PathBuf::from(job["root"].as_str().unwrap());
    let kind = job["kind"].as_str().unwrap();
    let capture = match kind {
        "probe" => probe_job(&job),
        "claude" => claude_job(&job, &root),
        "codex" => codex_job(&job, &root),
        other => panic!("unknown job {other}"),
    };
    std::fs::write(
        root.join("capture").join(format!("{kind}.json")),
        capture.to_string(),
    )
    .unwrap();
}

// ---------------------------------------------------------------------------
// Fake endpoints and child processes, inside the sandbox

type Reply = fn(&Value) -> (u16, &'static str, String);

/// An HTTP/1.1 server on loopback that records every request (method, path,
/// header names and body, never header values) and answers each through
/// `reply`, closing the connection after one exchange.
struct FakeServer {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl FakeServer {
    fn start(reply: Reply) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let recorded = Arc::clone(&recorded);
                thread::spawn(move || {
                    if let Some(request) = exchange(stream, reply) {
                        recorded.lock().unwrap().push(request);
                    }
                });
            }
        });
        Self { address, requests }
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// The requests recorded so far, which are then forgotten.
    fn take(&self) -> Vec<Value> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

fn exchange(stream: TcpStream, reply: Reply) -> Option<Value> {
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .ok()?;
    let mut writer = stream.try_clone().ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut headers = Vec::new();
    let mut length = 0;
    let mut chunked = false;
    let mut encoding = None;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        let (name, value) = header.split_once(':')?;
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "content-length" => length = value.parse().ok()?,
            "transfer-encoding" => chunked = value.eq_ignore_ascii_case("chunked"),
            "content-encoding" => encoding = Some(value.to_owned()),
            _ => {}
        }
        headers.push(name);
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            let mut size = String::new();
            reader.read_line(&mut size).ok()?;
            let size = usize::from_str_radix(size.trim().split(';').next()?, 16).ok()?;
            let mut chunk = vec![0; size + 2];
            reader.read_exact(&mut chunk).ok()?;
            if size == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..size]);
        }
    } else {
        body.resize(length, 0);
        reader.read_exact(&mut body).ok()?;
    }
    let request = json!({
        "method": method,
        "path": path,
        "headers": headers,
        "content_encoding": encoding,
        "body": serde_json::from_slice::<Value>(&body)
            .unwrap_or_else(|_| json!({"unparsed_bytes": body.len()})),
    });
    let (status, content_type, text) = reply(&request);
    let head = format!(
        "HTTP/1.1 {status} {}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n",
        if status == 200 { "OK" } else { "Not Found" },
        text.len()
    );
    writer.write_all(head.as_bytes()).ok()?;
    writer.write_all(text.as_bytes()).ok()?;
    writer.flush().ok()?;
    Some(request)
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn not_found() -> (u16, &'static str, String) {
    (
        404,
        "application/json",
        json!({"type": "error", "error": {"type": "not_found_error", "message": "fake"}})
            .to_string(),
    )
}

/// A fake Anthropic Messages endpoint: one text reply, streamed or not.
fn messages_reply(request: &Value) -> (u16, &'static str, String) {
    let path = request["path"].as_str().unwrap_or_default();
    if request["method"] != "POST" || !path.starts_with("/v1/messages") {
        return not_found();
    }
    if path.starts_with("/v1/messages/count_tokens") {
        return (
            200,
            "application/json",
            json!({"input_tokens": 10}).to_string(),
        );
    }
    let model = request["body"]["model"].clone();
    let usage = json!({"input_tokens": 10, "output_tokens": 5});
    if request["body"]["stream"] != true {
        let message = json!({
            "id": "msg_gate", "type": "message", "role": "assistant", "model": model,
            "content": [{"type": "text", "text": REPLY}],
            "stop_reason": "end_turn", "stop_sequence": null, "usage": usage,
        });
        return (200, "application/json", message.to_string());
    }
    let events = [
        json!({"type": "message_start", "message": {
            "id": "msg_gate", "type": "message", "role": "assistant", "model": model,
            "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 10, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0,
               "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0,
               "delta": {"type": "text_delta", "text": REPLY}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn",
               "stop_sequence": null}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ];
    (200, "text/event-stream", sse(&events))
}

/// A fake OpenAI Responses endpoint: one assistant message, streamed.
fn responses_reply(request: &Value) -> (u16, &'static str, String) {
    let path = request["path"].as_str().unwrap_or_default();
    if request["method"] != "POST" || !path.starts_with("/v1/responses") {
        return not_found();
    }
    let item = json!({
        "type": "message", "id": "msg_gate", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": REPLY, "annotations": []}],
    });
    let events = [
        json!({"type": "response.created",
               "response": {"id": "resp_gate", "status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0,
               "item": {"type": "message", "id": "msg_gate", "role": "assistant",
                        "status": "in_progress", "content": []}}),
        json!({"type": "response.output_text.delta", "item_id": "msg_gate",
               "output_index": 0, "content_index": 0, "delta": REPLY}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": {
            "id": "resp_gate", "status": "completed", "output": [item],
            "usage": {"input_tokens": 100, "input_tokens_details": {"cached_tokens": 0},
                      "output_tokens": 5, "output_tokens_details": {"reasoning_tokens": 0},
                      "total_tokens": 105}}}),
    ];
    (200, "text/event-stream", sse(&events))
}

/// Waits for `child` up to `limit` (killing it then) and returns its exit
/// code and output.
fn finish(mut child: Child, limit: Duration) -> Value {
    let stdout = child.stdout.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            text
        })
    });
    let stderr = child.stderr.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            text
        })
    });
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(50));
    };
    let collect =
        |reader: Option<thread::JoinHandle<String>>| reader.map(|reader| reader.join().unwrap());
    json!({
        "code": status.and_then(|status| status.code()),
        "timed_out": status.is_none(),
        "stdout": collect(stdout),
        "stderr": collect(stderr),
    })
}

/// A private `codex app-server` on stdio.
struct AppServer {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    notifications: Vec<Value>,
    next_id: u64,
}

impl AppServer {
    fn start(binary: &Path, work: &Path) -> Self {
        let mut child = Command::new(binary)
            .arg("app-server")
            .current_dir(work)
            .env(KEY_VARIABLE, DUMMY_KEY)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, messages) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(message) = serde_json::from_str::<Value>(&line)
                    && sender.send(message).is_err()
                {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            messages,
            notifications: Vec::new(),
            next_id: 1,
        }
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn receive(&mut self, deadline: Instant) -> Option<Value> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.messages.recv_timeout(left) {
                Ok(message) if message.get("method").is_some() && message.get("id").is_some() => {
                    // A request from the server: nothing here grants anything.
                    let refusal = json!({"id": message["id"],
                        "error": {"code": -32601, "message": "not supported by the gate"}});
                    self.send(&refusal);
                }
                Ok(message) => return Some(message),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return None,
            }
        }
    }

    /// Sends a request and returns the whole response, with its `result` or
    /// `error`.
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"id": id, "method": method, "params": params}));
        let deadline = Instant::now() + Duration::from_secs(60);
        while let Some(message) = self.receive(deadline) {
            if message["id"] == id {
                return message;
            }
            self.notifications.push(message);
        }
        json!({"error": {"message": format!("no response to {method}")}})
    }

    fn wait_for(&mut self, method: &str, limit: Duration) -> Value {
        if let Some(found) = self.notifications.iter().find(|n| n["method"] == method) {
            return found.clone();
        }
        let deadline = Instant::now() + limit;
        while let Some(message) = self.receive(deadline) {
            if message["method"] == method {
                return message;
            }
            self.notifications.push(message);
        }
        Value::Null
    }

    fn stop(mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut text = String::new();
        if let Some(mut stderr) = self.child.stderr.take() {
            let _ = stderr.read_to_string(&mut text);
        }
        text
    }
}

// ---------------------------------------------------------------------------
// Jobs, inside the sandbox

fn probe_job(job: &Value) -> Value {
    let root = Path::new(job["root"].as_str().unwrap());
    let outcome = |result: std::io::Result<()>| match result {
        Ok(()) => json!("ok"),
        Err(error) => json!(format!("{:?}", error.kind())),
    };
    let remote =
        TcpStream::connect_timeout(&"192.0.2.1:9".parse().unwrap(), Duration::from_secs(3))
            .map(drop);
    let loopback = (|| {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        TcpStream::connect(listener.local_addr()?).map(drop)
    })();
    let inside = root.join("tmp/probe.sock");
    let unix_inside = (|| {
        let _listener = UnixListener::bind(&inside)?;
        UnixStream::connect(&inside).map(drop)
    })();
    let unix_outside = UnixStream::connect(job["outside_socket"].as_str().unwrap()).map(drop);
    let write_outside = std::fs::write(job["outside_file"].as_str().unwrap(), "x");
    let write_inside = std::fs::write(root.join("tmp/probe.txt"), "x");
    // The keychain services, looked up by name (nothing is asked of them).
    let mach = cfg!(target_os = "macos").then(|| mach_lookups(&lookup_names(), |_| {}));
    // Linux: the network namespace, and the devices its routes use.
    let network = cfg!(target_os = "linux").then(|| {
        json!({
            "namespace": network_namespace(),
            "route_devices": route_devices(),
        })
    });
    json!({
        "remote_tcp": outcome(remote),
        "loopback_tcp": outcome(loopback),
        "unix_inside": outcome(unix_inside),
        "unix_outside": outcome(unix_outside),
        "write_outside": outcome(write_outside),
        "write_inside": outcome(write_inside),
        "mach": mach,
        "network": network,
    })
}

/// Linux: the network namespace this process is in, as `net:[inode]`.
fn network_namespace() -> String {
    std::fs::read_link("/proc/self/ns/net").map_or_else(
        |error| format!("{:?}", error.kind()),
        |target| target.to_string_lossy().into_owned(),
    )
}

/// Linux: the devices that this namespace's IPv4 and IPv6 routes use, each
/// once. A namespace whose routes all use `lo` cannot reach another host,
/// whatever down devices (such as the kernel's fallback tunnels) it holds.
fn route_devices() -> Vec<String> {
    let mut devices: Vec<String> = Vec::new();
    // `/proc/net/route` names the device first, after a header line;
    // `/proc/net/ipv6_route` names it last. A missing table has no routes.
    let ipv4 = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let ipv6 = std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default();
    let names = ipv4
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .chain(
            ipv6.lines()
                .filter_map(|line| line.split_whitespace().last()),
        );
    for name in names {
        if !devices.iter().any(|known| known == name) {
            devices.push(name.to_owned());
        }
    }
    devices
}

fn claude_job(job: &Value, root: &Path) -> Value {
    let binary = job["binary"].as_str().unwrap();
    let server = FakeServer::start(messages_reply);
    let mut runs = serde_json::Map::new();
    for run in job["runs"].as_array().unwrap() {
        let mut command = Command::new(binary);
        command.arg("-p");
        if let Some(path) = run["file"].as_str() {
            command.arg("--resume").arg(path).arg(QUESTION);
        } else {
            // Only the private profile can supply this command. Tools remain
            // disabled. The fake endpoint sees the expanded instructions.
            command.arg("/import-quip-to-claude");
        }
        let child = command
            .args([
                "--tools",
                "",
                "--max-turns",
                "1",
                "--output-format",
                "json",
                "--strict-mcp-config",
            ])
            .current_dir(root.join("work"))
            .env("ANTHROPIC_BASE_URL", server.url())
            .env("ANTHROPIC_API_KEY", DUMMY_KEY)
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("DISABLE_AUTOUPDATER", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let process = finish(child, CLI_LIMIT);
        runs.insert(
            run["name"].as_str().unwrap().to_owned(),
            json!({"process": process, "requests": server.take()}),
        );
    }
    Value::Object(runs)
}

fn codex_job(job: &Value, root: &Path) -> Value {
    let binary = Path::new(job["binary"].as_str().unwrap());
    let server = FakeServer::start(responses_reply);
    let config = root.join("codex/config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains(PLACEHOLDER_URL));
    std::fs::write(
        &config,
        text.replace(PLACEHOLDER_URL, &format!("{}/v1", server.url())),
    )
    .unwrap();
    let thread_id = job["thread"].as_str().unwrap();
    let mut app = AppServer::start(binary, &root.join("work"));
    let initialize = app.request(
        "initialize",
        json!({"clientInfo": {"name": "quip_gate", "title": "Quip resume gate",
                              "version": "0.0.0"}, "capabilities": {}}),
    );
    app.send(&json!({"method": "initialized"}));
    let skills = app.request(
        "skills/list",
        json!({"cwds": [root.join("work")], "forceReload": true}),
    );
    // Listing may lag a fresh home's first scan.
    let deadline = Instant::now() + Duration::from_secs(15);
    let list = loop {
        let list = app.request(
            "thread/list",
            json!({"modelProviders": [PROVIDER], "limit": 50}),
        );
        let listed = list["result"]["data"]
            .as_array()
            .is_some_and(|threads| threads.iter().any(|thread| thread["id"] == thread_id));
        if listed || Instant::now() > deadline {
            break list;
        }
        thread::sleep(Duration::from_millis(250));
    };
    let read = app.request(
        "thread/read",
        json!({"threadId": thread_id, "includeTurns": true}),
    );
    let resume = app.request("thread/resume", json!({"threadId": thread_id}));
    let turn = app.request(
        "turn/start",
        json!({"threadId": thread_id, "input": [{"type": "text", "text": QUESTION}]}),
    );
    let completed = app.wait_for("turn/completed", CLI_LIMIT);
    let requests = server.take();
    let unconfigured = app.request(
        "thread/resume",
        json!({"threadId": job["unconfigured"].as_str().unwrap()}),
    );
    let placeholder = app.request(
        "thread/resume",
        json!({"threadId": job["placeholder"].as_str().unwrap()}),
    );
    let stderr = app.stop();
    json!({
        "initialize": initialize,
        "skills": skills,
        "list": list,
        "read": read,
        "resume": resume,
        "turn": turn,
        "completed": completed,
        "requests": requests,
        "unconfigured": unconfigured,
        "placeholder": placeholder,
        "stderr": stderr,
    })
}

// ---------------------------------------------------------------------------
// Reading transcripts and requests

/// The text blocks and tool results of a message's content, in order.
fn content_texts(content: &Value) -> Vec<String> {
    match content {
        Value::String(text) => vec![text.clone()],
        Value::Array(blocks) => blocks
            .iter()
            .flat_map(|block| match block["type"].as_str() {
                Some("text" | "input_text" | "output_text") => {
                    vec![block["text"].as_str().unwrap_or_default().to_owned()]
                }
                Some("tool_result") => content_texts(&block["content"]),
                _ => Vec::new(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// What a Claude Code transcript shows the model, entry by entry.
fn claude_transcript_texts(jsonl: &str) -> Vec<String> {
    jsonl
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| matches!(entry["type"].as_str(), Some("user" | "assistant")))
        .flat_map(|entry| content_texts(&entry["message"]["content"]))
        .collect()
}

/// The message texts of a Codex rollout, in order.
fn rollout_texts(jsonl: &str) -> Vec<String> {
    jsonl
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["type"] == "response_item" && line["payload"]["type"] == "message")
        .flat_map(|line| content_texts(&line["payload"]["content"]))
        .collect()
}

/// Asserts that every text in `expected` is contained in a block of
/// `seen`, in order (two may share a block).
fn assert_in_order(expected: &[String], seen: &[String], what: &str) {
    let mut cursor = 0;
    for text in expected {
        let text = text.trim();
        match seen[cursor..].iter().position(|block| block.contains(text)) {
            Some(offset) => cursor += offset,
            None => panic!("{what}: {text:?} is missing or out of order in {seen:#?}"),
        }
    }
}

/// Each message's role and blocks, with text cut short, for failure
/// messages.
fn outline(messages: &[Value]) -> Value {
    let cut = |text: &str| text.chars().take(120).collect::<String>();
    messages
        .iter()
        .map(|message| {
            let blocks: Vec<Value> = match &message["content"] {
                Value::String(text) => vec![json!(cut(text))],
                Value::Array(blocks) => blocks
                    .iter()
                    .map(|block| {
                        json!({
                            "type": block["type"],
                            "text": cut(&content_texts(&json!([block])).join(" | ")),
                        })
                    })
                    .collect(),
                other => vec![other.clone()],
            };
            json!({"role": message["role"], "blocks": blocks})
        })
        .collect()
}

/// The one model request of a resumed run.
fn messages_request(run: &Value) -> &Value {
    let requests: Vec<&Value> = run["requests"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|request| {
            request["path"]
                .as_str()
                .is_some_and(|path| path.starts_with("/v1/messages?") || path == "/v1/messages")
        })
        .collect();
    assert_eq!(requests.len(), 1, "{run:#}");
    requests[0]
}

fn session_file(root: &Root, exported: &Value) -> (PathBuf, Vec<u8>) {
    let path = PathBuf::from(exported["path"].as_str().unwrap());
    assert!(path.starts_with(root.join("claude/projects")), "{exported}");
    let bytes = std::fs::read(&path).unwrap();
    (path, bytes)
}

// ---------------------------------------------------------------------------
// Synthetic sessions

fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}

fn assistant(id: &str, content: Value) -> Value {
    json!({"role": "assistant", "id": id, "model": "claude-test", "content": content})
}

fn text(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

/// A session written straight through the Claude writer library with
/// structured `tool_use` and `tool_result` blocks, the shape a `claude -p`
/// transport would write.
fn structured_session(root: &Root) -> PathBuf {
    let work = root.join("work");
    let (session_id, ids) = derived_identity(b"quip resume gate structured session");
    let header = SessionHeader {
        session_id,
        cwd: work.to_str().unwrap().to_owned(),
        version: Some("2.1.340".to_owned()),
        git_branch: None,
        entrypoint: Entrypoint::Cli,
        single_text: SingleText::String,
        title: Some("Gate structured session".to_owned()),
        started_at_ms: 1_764_583_200_000,
        ids,
    };
    let entries = [
        Entry::User(vec![UserBlock::Text("GATE-D-1 Run the tests.".to_owned())]),
        Entry::Assistant {
            message_id: None,
            model: None,
            content: vec![
                AssistantBlock::Text("GATE-D-2 Running them.".to_owned()),
                AssistantBlock::ToolUse {
                    id: "toolu_gate_1".to_owned(),
                    name: "Bash".to_owned(),
                    input: json!({"command": "cargo test"}),
                },
            ],
            stop_reason: StopReason::ToolUse,
            usage: None,
        },
        Entry::User(vec![UserBlock::ToolResult {
            tool_use_id: "toolu_gate_1".to_owned(),
            content: vec![ToolResultContent::Text(
                "GATE-D-3 test result: ok. 12 passed".to_owned(),
            )],
            is_error: false,
        }]),
        Entry::Assistant {
            message_id: None,
            model: None,
            content: vec![AssistantBlock::Text("GATE-D-4 All tests pass.".to_owned())],
            stop_reason: StopReason::EndTurn,
            usage: None,
        },
    ];
    let rendered = render(&header, &entries).unwrap();
    let directory = claude::projects_dir(&root.join("claude"), &work)
        .unwrap()
        .candidates()
        .remove(0);
    std::fs::create_dir_all(&directory).unwrap();
    match create_new(&directory, &rendered.file_name, &rendered.bytes).unwrap() {
        Created::Written { path } => path,
        Created::AlreadyExists { path, .. } => panic!("{} exists", path.display()),
    }
}

/// Twelve turns of about 500 tokens, the first carrying the codeword, so
/// that a budget of a few thousand tokens keeps the last turns and
/// summarizes the early ones.
fn long_session(marker: char) -> Vec<Value> {
    let detail = " The table keeps its old rows readable while the new layout fills, and the \
                  test reads both before and after the switch.";
    let mut messages = Vec::new();
    for turn in 1..=12 {
        let prompt = if turn == 1 {
            format!("GATE-{marker}-P1 {CODEWORD} Plan the storage migration in twelve steps.")
        } else {
            format!("GATE-{marker}-P{turn} Continue with step {turn} of the migration.")
        };
        messages.push(user(&prompt));
        messages.push(assistant(
            &format!("msg_{marker}{turn}"),
            json!([text(&format!(
                "GATE-{marker}-R{turn} Step {turn} moves one table to the new layout.{}",
                detail.repeat(16)
            ))]),
        ));
    }
    messages
}

// ---------------------------------------------------------------------------
// The gates

/// V-7: Claude Code resumes the verbatim, compacted and fenced-tools
/// exports, and a structured session rendered through the library.
#[test]
fn claude_code_resumes_quips_exports() {
    let Some(binary) = gate_binary(CLAUDE_GATE) else {
        return;
    };
    let root = Root::new();
    let quip = Quip::start(&root);
    quip.install_companion("claude");
    let mut runs = Vec::new();

    // Verbatim, with a thinking block the export leaves out.
    let chat = quip.import(
        "5b0e8c1e-0000-4000-8000-0000000000a1",
        &[
            user("GATE-A-1 Which file holds the parser?"),
            assistant(
                "msg_a1",
                json!([
                    {"type": "thinking", "thinking": "GATE-THINKING private", "signature": "c2ln"},
                    text("GATE-A-2 The parser is in src/parse.rs."),
                ]),
            ),
            user("GATE-A-3 Add a test for it."),
            assistant("msg_a2", json!([text("GATE-A-4 Added tests/parse.rs.")])),
        ],
    );
    let exported = quip.export(&chat, "claude", &[]);
    assert_eq!(exported["fit"]["plan"], "verbatim", "{exported}");
    assert_eq!(exported["thinking_omitted"], 1, "{exported}");
    runs.push(("verbatim", session_file(&root, &exported)));

    // Compacted: the early turns are summarized, and the summary holds the
    // codeword from the first prompt.
    let chat = quip.import("5b0e8c1e-0000-4000-8000-0000000000b1", &long_session('B'));
    let exported = quip.export(&chat, "claude", &["--budget-tokens", "6000"]);
    assert_eq!(exported["fit"]["plan"], "tiered", "{exported}");
    assert!(exported["fit"]["summarized_turns"].as_u64().unwrap() > 0);
    assert!(exported["fit"]["verbatim_turns"].as_u64().unwrap() >= 2);
    let (path, bytes) = session_file(&root, &exported);
    let written = String::from_utf8(bytes.clone()).unwrap();
    assert!(written.contains("\"compact_boundary\""), "{written}");
    assert!(written.contains(CODEWORD), "{written}");
    runs.push(("compacted", (path, bytes)));

    // Parallel tool calls rendered as text, one output holding a fence.
    let chat = quip.import(
        "5b0e8c1e-0000-4000-8000-0000000000c1",
        &[
            user("GATE-C-1 Check both config files."),
            assistant(
                "msg_c1",
                json!([
                    text("GATE-C-2 Reading both."),
                    {"type": "tool_use", "id": "toolu_c1", "name": "Bash",
                     "input": {"command": "cat a.toml"}},
                    {"type": "tool_use", "id": "toolu_c2", "name": "Bash",
                     "input": {"command": "cat notes.md"}},
                ]),
            ),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_c1",
                 "content": "GATE-C-3 key = 1"},
                {"type": "tool_result", "tool_use_id": "toolu_c2",
                 "content": "GATE-C-4 Notes\n```rust\nfn main() {}\n```\nend of notes"},
            ]}),
            assistant("msg_c2", json!([text("GATE-C-5 Both files are fine.")])),
        ],
    );
    let exported = quip.export(&chat, "claude", &[]);
    let (path, bytes) = session_file(&root, &exported);
    let written = String::from_utf8(bytes.clone()).unwrap();
    assert!(written.contains("tool-output"), "{written}");
    assert!(!written.contains("\"tool_use\""), "{written}");
    runs.push(("fenced", (path, bytes)));

    // Structured blocks, through the library.
    let path = structured_session(&root);
    let bytes = std::fs::read(&path).unwrap();
    runs.push(("structured", (path, bytes)));

    let job = json!({
        "kind": "claude",
        "root": root.path,
        "binary": binary,
        "runs": runs.iter().map(|(name, (path, _))| json!({"name": name, "file": path}))
            .chain([json!({"name": "import-skill"})])
            .collect::<Vec<_>>(),
    });
    let capture = run_sandboxed(&root, job, Some(&binary));

    let skill = &capture["import-skill"];
    assert_eq!(skill["process"]["code"], 0);
    let request = messages_request(skill);
    let expanded = request["body"]["messages"].to_string();
    assert!(expanded.contains("quip session export <CHAT> --to claude --dry-run --json"));
    assert!(!expanded.contains("import-quip-to-codex"));

    for (name, (path, before)) in &runs {
        let run = &capture[name];
        let process = &run["process"];
        assert_eq!(process["code"], 0, "{name}: {run:#}");
        let result: Value = serde_json::from_str(process["stdout"].as_str().unwrap())
            .unwrap_or_else(|error| panic!("{name}: {error}: {run:#}"));
        assert_eq!(result["subtype"], "success", "{name}: {result}");
        assert!(result["result"].as_str().unwrap().contains(REPLY));

        let request = messages_request(run);
        let messages = request["body"]["messages"].as_array().unwrap();
        // Claude Code adds its own `system` turns (environment details);
        // the conversation around them alternates.
        let conversation = messages
            .iter()
            .filter(|message| message["role"] != "system");
        for (index, message) in conversation.enumerate() {
            let role = if index % 2 == 0 { "user" } else { "assistant" };
            assert_eq!(
                message["role"],
                role,
                "{name}: roles alternate: {:#}",
                outline(messages)
            );
            if let Some(blocks) = message["content"].as_array() {
                for block in blocks {
                    let kind = block["type"].as_str().unwrap_or_default();
                    assert!(
                        !kind.contains("thinking"),
                        "{name}: a {kind} block was sent"
                    );
                }
            }
        }
        let request_text = request["body"].to_string();
        assert!(!request_text.contains("GATE-THINKING"), "{name}");
        let seen: Vec<String> = messages
            .iter()
            .flat_map(|message| content_texts(&message["content"]))
            .collect();
        let mut expected = claude_transcript_texts(std::str::from_utf8(before).unwrap());
        expected.push(QUESTION.to_owned());
        assert_in_order(&expected, &seen, name);
        if *name == "compacted" {
            assert!(request_text.contains(CODEWORD), "{request:#}");
        }
        if *name == "fenced" {
            assert!(request_text.contains("fn main() {}"), "{request:#}");
        }
        if *name == "structured" {
            let call = messages
                .iter()
                .position(|message| {
                    message["role"] == "assistant"
                        && message["content"].as_array().is_some_and(|blocks| {
                            blocks.iter().any(|block| {
                                block["type"] == "tool_use" && block["id"] == "toolu_gate_1"
                            })
                        })
                })
                .unwrap_or_else(|| panic!("no tool_use block: {request:#}"));
            let answer = &messages[call + 1]["content"][0];
            assert_eq!(answer["type"], "tool_result", "{request:#}");
            assert_eq!(answer["tool_use_id"], "toolu_gate_1", "{request:#}");
        }

        // The export is still the file's prefix, appended to or not.
        let after = std::fs::read(path).unwrap();
        assert!(
            after.starts_with(before),
            "{name}: the export was rewritten"
        );
    }
    root.assert_no_credentials();
}

/// V-8: a private `codex app-server` lists, reads and resumes an export,
/// replays it on the next turn, refuses a thread stamped with an
/// unconfigured provider and resumes one with the placeholder version.
#[test]
fn codex_resumes_quips_exports() {
    let Some(binary) = gate_binary(CODEX_GATE) else {
        return;
    };
    let root = Root::new();
    let work = root.join("work");
    std::fs::write(
        root.join("codex/config.toml"),
        format!(
            "model = \"fake-large\"\nmodel_provider = \"{PROVIDER}\"\n\n\
             [projects.\"{}\"]\ntrust_level = \"trusted\"\n\n\
             [model_providers.{PROVIDER}]\nname = \"Quip gate\"\n\
             base_url = \"{PLACEHOLDER_URL}\"\nwire_api = \"responses\"\n\
             env_key = \"{KEY_VARIABLE}\"\nsupports_websockets = false\n\
             requires_openai_auth = false\n",
            work.display()
        ),
    )
    .unwrap();
    let quip = Quip::start(&root);
    quip.install_companion("codex");
    let chat = quip.import("5b0e8c1e-0000-4000-8000-0000000000e1", &long_session('E'));

    // Something is elided, so the thread opens with a note turn.
    let exported = quip.export(&chat, "codex", &["--budget-tokens", "6000"]);
    assert_eq!(exported["provider"]["id"], PROVIDER, "{exported}");
    assert_eq!(exported["fit"]["plan"], "tiered", "{exported}");
    assert!(exported["fit"]["summarized_turns"].as_u64().unwrap() > 0);
    assert!(exported["fit"]["verbatim_turns"].as_u64().unwrap() >= 2);
    let thread = exported["external_session_id"].as_str().unwrap().to_owned();
    let rollout = PathBuf::from(exported["path"].as_str().unwrap());
    assert!(
        rollout.starts_with(root.join("codex/sessions")),
        "{exported}"
    );
    let written = std::fs::read_to_string(&rollout).unwrap();
    assert!(written.contains("quip-note"), "{written}");

    // Without `codex` on PATH the export records version 0.0.0.
    let placeholder = quip.export_with_path(
        &chat,
        "codex",
        &["--budget-tokens", "6000"],
        "/usr/bin:/bin",
    );
    let placeholder_text = std::fs::read_to_string(placeholder["path"].as_str().unwrap()).unwrap();
    let meta: Value = serde_json::from_str(placeholder_text.lines().next().unwrap()).unwrap();
    assert_eq!(meta["payload"]["cli_version"], "0.0.0", "{meta}");

    // A copy stamped with a provider the config does not define.
    let unconfigured = "0193b000-0000-7000-8000-0000000000ad";
    let mut lines: Vec<String> = written.lines().map(str::to_owned).collect();
    let mut meta: Value = serde_json::from_str(&lines[0]).unwrap();
    meta["payload"]["id"] = json!(unconfigured);
    meta["payload"]["model_provider"] = json!(UNCONFIGURED);
    lines[0] = meta.to_string();
    let name = rollout
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .replace(&thread, unconfigured);
    std::fs::write(rollout.with_file_name(name), lines.join("\n") + "\n").unwrap();

    let job = json!({
        "kind": "codex",
        "root": root.path,
        "binary": binary,
        "thread": thread,
        "unconfigured": unconfigured,
        "placeholder": placeholder["external_session_id"],
    });
    let capture = run_sandboxed(&root, job, Some(&binary));
    let context = |what: &str| format!("{what}: stderr {}", capture["stderr"]);

    assert!(
        capture["initialize"]["result"].is_object(),
        "{}",
        context("initialize")
    );
    let skills = capture["skills"]["result"]["data"].as_array().unwrap();
    let entry = skills.iter().find(|row| row["cwd"] == json!(work)).unwrap();
    let skills = entry["skills"].as_array().unwrap();
    assert!(skills.iter().any(|skill| {
        skill["name"] == "import-quip-to-codex"
            && skill["enabled"] == true
            && skill["path"] == json!(root.join("codex/skills/import-quip-to-codex/SKILL.md"))
    }));
    assert!(
        !skills
            .iter()
            .any(|skill| skill["name"] == "import-quip-to-claude")
    );
    let listed = capture["list"]["result"]["data"].as_array().unwrap();
    let entry = listed
        .iter()
        .find(|entry| entry["id"] == thread.as_str())
        .unwrap_or_else(|| panic!("not listed: {:#}", capture["list"]));
    assert_eq!(entry["modelProvider"], PROVIDER);
    let read = &capture["read"]["result"]["thread"];
    assert_eq!(read["id"], thread.as_str(), "{:#}", capture["read"]);
    assert!(
        !read["turns"].as_array().unwrap().is_empty(),
        "{:#}",
        capture["read"]
    );
    assert_eq!(
        capture["resume"]["result"]["thread"]["id"],
        thread.as_str(),
        "{}",
        context(&capture["resume"].to_string())
    );
    assert!(
        capture["turn"]["result"].is_object(),
        "{:#}",
        capture["turn"]
    );
    assert_eq!(
        capture["completed"]["method"],
        "turn/completed",
        "{}",
        context("turn/completed")
    );

    // The replayed history: the note turn, the export's prompts and replies
    // in order, then the new prompt.
    let requests: Vec<&Value> = capture["requests"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|request| {
            request["path"]
                .as_str()
                .unwrap_or_default()
                .starts_with("/v1/responses")
        })
        .collect();
    assert_eq!(requests.len(), 1, "{:#}", capture["requests"]);
    let input = requests[0]["body"]["input"].as_array().unwrap();
    let seen: Vec<String> = input
        .iter()
        .filter(|item| item["type"] == "message")
        .flat_map(|item| content_texts(&item["content"]))
        .collect();
    let mut expected = rollout_texts(&written);
    assert!(
        expected[0].starts_with("Continued from Quip"),
        "{expected:#?}"
    );
    expected.push(QUESTION.to_owned());
    assert_in_order(&expected, &seen, "codex");
    let last_user = input
        .iter()
        .rev()
        .find(|item| item["type"] == "message" && item["role"] == "user")
        .unwrap();
    assert!(last_user.to_string().contains(QUESTION));

    // An unconfigured provider is refused; the placeholder version resumes.
    let refusal = capture["unconfigured"]["error"].to_string();
    assert!(
        refusal.contains("modelProviderNotConfigured"),
        "{:#}",
        capture["unconfigured"]
    );
    assert_eq!(
        capture["placeholder"]["result"]["thread"]["cliVersion"], "0.0.0",
        "{:#}",
        capture["placeholder"]
    );
    root.assert_no_credentials();
}

/// The sandbox both gates use: loopback works, nothing else on the network
/// does, Unix sockets and writes work only inside the root, and on macOS the
/// keychain services cannot be looked up. Each refusal is told apart from
/// what an unsandboxed process in the same environment gets: a lookup of the
/// same names outside, and on Linux, where an offline host also reports a
/// remote address unreachable, a network namespace of its own whose routes
/// all use loopback.
#[test]
fn the_gate_sandbox_keeps_to_loopback_and_the_temporary_root() {
    if sandbox().is_none() {
        let gated = [CLAUDE_GATE, CODEX_GATE]
            .iter()
            .any(|variable| std::env::var_os(variable).is_some_and(|value| !value.is_empty()));
        assert!(!gated, "a gate is enabled but no sandbox is available");
        eprintln!("no sandbox-exec or working bwrap: sandbox check skipped");
        return;
    }
    let root = Root::new();
    let outside = tempfile::Builder::new()
        .prefix("quip-gate-outside-")
        .tempdir_in("/tmp")
        .unwrap();
    let outside_path = std::fs::canonicalize(outside.path()).unwrap();
    let socket = outside_path.join("outside.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let outside_file = outside_path.join("written.txt");
    let job = json!({
        "kind": "probe",
        "root": root.path,
        "outside_socket": socket,
        "outside_file": outside_file,
    });
    let probe = run_sandboxed(&root, job, None);

    assert_eq!(probe["loopback_tcp"], "ok", "{probe}");
    assert_eq!(probe["unix_inside"], "ok", "{probe}");
    assert_eq!(probe["write_inside"], "ok", "{probe}");
    assert_ne!(probe["unix_outside"], "ok", "{probe}");
    assert_ne!(probe["write_outside"], "ok", "{probe}");
    assert!(!outside_file.exists());
    assert!(listener.accept().is_err(), "the outside socket was reached");
    if cfg!(target_os = "macos") {
        // The sandbox refuses the connect itself; no route is involved.
        assert_eq!(
            probe["remote_tcp"], "PermissionDenied",
            "a connection to a non-loopback address was not refused: {probe}"
        );
        // The same lookups in the same environment, without the sandbox.
        let outside = mach_lookups(&lookup_names(), |command| {
            command
                .current_dir(root.join("work"))
                .env_clear()
                .envs(root.environment())
                .env("PATH", "/usr/bin:/bin");
        });
        let inside = &probe["mach"];
        assert_eq!(outside[CONTROL_SERVICE], true, "{outside}");
        assert_eq!(outside[KEYCHAIN_PROBES[0]], true, "{outside}");
        assert_eq!(
            inside[CONTROL_SERVICE], true,
            "lookups do not work in the sandbox: {probe}"
        );
        for name in KEYCHAIN_PROBES {
            assert_eq!(
                inside[name], false,
                "{name} can be looked up in the sandbox: {probe}"
            );
        }
    } else {
        let network = &probe["network"];
        assert_ne!(
            network["namespace"].as_str(),
            Some(network_namespace().as_str()),
            "the sandbox shares the test's network namespace: {probe}"
        );
        assert!(
            network["namespace"]
                .as_str()
                .is_some_and(|name| name.starts_with("net:[")),
            "{probe}"
        );
        assert_eq!(
            network["route_devices"],
            json!(["lo"]),
            "the sandbox can route beyond loopback: {probe}"
        );
        assert!(
            matches!(
                probe["remote_tcp"].as_str(),
                Some("NetworkUnreachable" | "PermissionDenied")
            ),
            "a connection to a non-loopback address was not refused: {probe}"
        );
    }
    root.assert_no_credentials();
}

/// Without their variables the gates pass without running anything.
#[test]
fn gates_skip_cleanly_without_their_binaries() {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "claude_code_resumes_quips_exports",
            "codex_resumes_quips_exports",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env_remove(CLAUDE_GATE)
        .env_remove(CODEX_GATE)
        .env_remove(JOB)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    assert!(text.contains("2 passed"), "{text}");
    for variable in [CLAUDE_GATE, CODEX_GATE] {
        assert!(
            text.contains(&format!("{variable} is not set: gate skipped")),
            "{text}"
        );
    }
}
