//! Environment snapshot values never leave the private environment store.
//!
//! Each terminal the test plays has random markers in its environment: two
//! variables with the same value, a value that would break naive JSON, a
//! variable whose name holds a marker, and markers in the paths that
//! `SHELL`, `PATH`, `TMPDIR`, `HOME`, `CLAUDE_CONFIG_DIR` and `CODEX_HOME`
//! name, which the daemon and its tools use. A private daemon, started with
//! none of them, runs a chat through a turn, a refresh, a turn after it, a
//! goal and its continuation, and an agent that pauses because its snapshot
//! is gone, which wakes its parent, and runs its turn once bound again. The
//! bash tool, run by the marked shell, an MCP server and an extension each
//! check the values without printing them. The CLI is then refused with
//! typed details, also for a refresh whose `SHELL` names no file and for a
//! chat whose shell is gone, whose goal blocks; lists and purges snapshots;
//! and exports the chat as HTML, JSONL and Claude Code and Codex sessions.
//!
//! Every byte that crossed the daemon's socket in either direction, every
//! request the fake model endpoint received, the MCP server's and the
//! extension's protocol messages, the daemon's standard output and error,
//! the output of every CLI command, the journal's files as the running
//! daemon left them after each stage, its write-ahead log among them, and
//! every file under the temporary root except the snapshot store are
//! searched for the values and the marked name: raw, base64 encoded at any
//! offset, and as the JSON array of numbers the snapshot store itself
//! writes, and in SQLite databases also value by value. Only `quip session
//! refresh-env --dry-run`, which runs in the client, may print names.
//!
//! Paths of resources found through the snapshot must be abbreviated on
//! every surface. Only a client writing a Claude Code or Codex session may
//! print the destination in its own terminal's directories.

use base64::Engine;
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_types::*;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command as Process, Output, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

const DEADLINE: Duration = Duration::from_secs(30);
const FAKE_CLAUDE: &str = include_str!("../../../fixtures/fake-cli/claude");
const FAKE_CODEX: &str = include_str!("../../../fixtures/fake-cli/codex");

/// A prompt holding this makes the fake model check the environment with
/// each tool the request offers: bash, then the MCP server, then the
/// extension.
const CHECK: &str = "CHECK-ENV";
/// A prompt holding this keeps the fake model's reply until the test
/// releases it, so the turn stays running.
const HOLD: &str = "HOLD-TURN";
const MCP_TOOL: &str = "mcp__probe__check";
const EXTENSION_TOOL: &str = "ext__probe__check";

/// Prints `env-ok-LABEL` only when both marker variables hold the same
/// value and the hostile value came through intact. The model sees the
/// command and its output, never a value.
const BASH_CHECK: &str = r#"hostile=$(printf '"\n }%s' "$QUIP_PRIVACY_TAIL"); test -n "$QUIP_PRIVACY_MARKER" && test "$QUIP_PRIVACY_MARKER" = "$QUIP_PRIVACY_EXPECTED" && test "$QUIP_PRIVACY_HOSTILE" = "$hostile" && echo "env-ok-$QUIP_PRIVACY_SNAPSHOT""#;

/// The probes' check, which sets `verdict`.
const PROBE_CHECK: &str = r#"if test -n "$QUIP_PRIVACY_MARKER" && test "$QUIP_PRIVACY_MARKER" = "$QUIP_PRIVACY_EXPECTED"; then verdict=env-ok; else verdict=env-missing; fi"#;

/// The terminals' shell, at a path that holds a marker.
const SHELL_SCRIPT: &str = "#!/bin/sh\nexec /bin/sh \"$@\"\n";

/// 32 random hexadecimal digits.
fn marker() -> String {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut bytes)
        .unwrap();
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The marker values of terminals A, B and C, the marker every terminal
/// puts after its hostile value, the marker in a variable's name, and the
/// markers in the paths that some variables name.
struct Markers {
    a: String,
    b: String,
    c: String,
    tail: String,
    name: String,
    /// In the path `SHELL` names, which the daemon checks at a refresh and
    /// before each turn.
    shell: String,
    /// In the directory `PATH` names first.
    path: String,
    /// In the directory `TMPDIR` names.
    tmp: String,
    /// In the directory `HOME` names, under which the terminals' agent
    /// directory holds global instructions.
    home: String,
    /// In the agent directory override under HOME.
    agent: String,
    /// In the directory `CLAUDE_CONFIG_DIR` names, where Quip finds skills.
    claude: String,
    /// In the directory `CODEX_HOME` names, where Quip finds skills.
    codex: String,
}

impl Markers {
    fn new() -> Self {
        Self {
            a: marker(),
            b: marker(),
            c: marker(),
            tail: marker(),
            // Variable names are upper case.
            name: marker().to_uppercase(),
            shell: marker(),
            path: marker(),
            tmp: marker(),
            home: marker(),
            agent: marker(),
            claude: marker(),
            codex: marker(),
        }
    }

    /// The markers that must stay in the snapshot store.
    fn strict(&self) -> [&str; 10] {
        [
            &self.a,
            &self.b,
            &self.c,
            &self.tail,
            &self.name,
            &self.shell,
            &self.path,
            &self.tmp,
            &self.home,
            &self.agent,
        ]
    }

    /// Only a client export's destination may contain these markers.
    fn placed(&self) -> [&str; 2] {
        [&self.claude, &self.codex]
    }

    /// Every marker in a value, which the refresh dry run must not print.
    fn values(&self) -> [&str; 11] {
        [
            &self.a,
            &self.b,
            &self.c,
            &self.tail,
            &self.shell,
            &self.path,
            &self.tmp,
            &self.home,
            &self.agent,
            &self.claude,
            &self.codex,
        ]
    }

    fn named(&self) -> String {
        format!("QUIP_PRIVACY_NAME_{}", self.name)
    }
}

/// What to look for: the marker, the base64 runs that encode it at each of
/// the three offsets a base64 encoder can start it at, and its bytes as a
/// JSON array of numbers, the form the snapshot store itself uses.
fn needles(marker: &str) -> Vec<Vec<u8>> {
    let bytes = marker.as_bytes();
    let engine = base64::engine::general_purpose::STANDARD_NO_PAD;
    let mut needles = vec![bytes.to_vec()];
    for start in 0..3 {
        needles.push(engine.encode(&bytes[start..start + 30]).into_bytes());
    }
    let numbers: Vec<String> = bytes.iter().map(u8::to_string).collect();
    needles.push(numbers.join(",").into_bytes());
    needles
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// The length of the runs `Search` indexes. Every needle is longer than
/// twice this, so each occurrence covers a whole run that starts at a
/// multiple of it.
const GRAM: usize = 8;

/// The forms of some markers, with every run of `GRAM` bytes in them, so
/// that a search reads one aligned run in `GRAM` of a haystack, which keeps
/// the journal's megabytes quick to search in a debug build.
struct Search {
    needles: Vec<Vec<u8>>,
    grams: std::collections::HashSet<[u8; GRAM]>,
    longest: usize,
}

impl Search {
    fn new(markers: &[&str]) -> Self {
        let needles: Vec<Vec<u8>> = markers.iter().flat_map(|marker| needles(marker)).collect();
        let grams = needles
            .iter()
            .flat_map(|needle| needle.windows(GRAM))
            .map(|gram| gram.try_into().unwrap())
            .collect();
        let longest = needles.iter().map(Vec::len).max().unwrap_or(0);
        assert!(needles.iter().all(|needle| needle.len() >= 2 * GRAM - 1));
        Self {
            needles,
            grams,
            longest,
        }
    }

    /// The first needle `bytes` holds.
    fn first(&self, bytes: &[u8]) -> Option<&[u8]> {
        (0..bytes.len().saturating_sub(GRAM - 1))
            .step_by(GRAM)
            .filter(|start| self.grams.contains(&bytes[*start..start + GRAM]))
            .find_map(|start| {
                let around = &bytes[start.saturating_sub(self.longest)
                    ..(start + GRAM + self.longest).min(bytes.len())];
                self.needles
                    .iter()
                    .find(|needle| contains(around, needle))
                    .map(Vec::as_slice)
            })
    }

    /// The first form of a marker that `bytes` holds, also once its white
    /// space is removed, as pretty-printed JSON spreads a number array over
    /// lines.
    fn find(&self, bytes: &[u8]) -> Option<String> {
        let compact: Vec<u8> = bytes
            .iter()
            .copied()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        self.first(bytes)
            .or_else(|| self.first(&compact))
            .map(|needle| String::from_utf8_lossy(needle).into_owned())
    }

    /// Fails when `bytes`, described by `what`, holds a form of a marker.
    fn assert_clean(&self, what: &str, bytes: &[u8]) {
        if let Some(form) = self.find(bytes) {
            panic!("{what} holds a snapshot marker ({form})");
        }
    }
}

/// The first form of one of `markers` that `bytes` holds.
fn holds(bytes: &[u8], markers: &[&str]) -> Option<String> {
    Search::new(markers).find(bytes)
}

/// Fails when `bytes`, described by `what`, holds any form of `markers`.
fn assert_clean(what: &str, bytes: &[u8], markers: &[&str]) {
    Search::new(markers).assert_clean(what, bytes);
}

/// `bytes` with every occurrence of each of `allowed` taken out.
fn without(bytes: &[u8], allowed: &[String]) -> Vec<u8> {
    let mut rest = bytes.to_vec();
    for allowed in allowed.iter().map(String::as_bytes) {
        let mut kept = Vec::with_capacity(rest.len());
        let mut at = 0;
        while at < rest.len() {
            if rest[at..].starts_with(allowed) {
                at += allowed.len();
            } else {
                kept.push(rest[at]);
                at += 1;
            }
        }
        rest = kept;
    }
    rest
}

/// The bytes of one direction of a connection with the base64 data of each
/// transfer decoded and put after them, in order, so that an export read
/// over the socket is searched as the export file is.
fn decode_transfers(stream: &[u8]) -> Vec<u8> {
    fn take(value: &mut Value, data: &mut Vec<u8>) {
        match value {
            Value::Object(fields) => {
                for (name, field) in fields.iter_mut() {
                    match field {
                        Value::String(encoded) if name == "base64" => {
                            if let Ok(decoded) =
                                base64::engine::general_purpose::STANDARD.decode(&*encoded)
                            {
                                data.extend(decoded);
                                encoded.clear();
                            }
                        }
                        field => take(field, data),
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| take(item, data)),
            _ => {}
        }
    }
    let (mut text, mut data) = (Vec::new(), Vec::new());
    for line in stream.split(|byte| *byte == b'\n') {
        match serde_json::from_slice::<Value>(line) {
            Ok(mut value) => {
                take(&mut value, &mut data);
                text.extend(serde_json::to_vec(&value).unwrap());
            }
            Err(_) => text.extend_from_slice(line),
        }
        text.push(b'\n');
    }
    text.extend(data);
    text
}

/// Only client export receipts may name the two files written.
enum Placed<'a> {
    Never,
    Within(&'a [String]),
}

/// The searches for the strict and the placed markers.
struct Searches {
    strict: Search,
    placed: Search,
}

impl Searches {
    fn new(markers: &Markers) -> Self {
        Self {
            strict: Search::new(&markers.strict()),
            placed: Search::new(&markers.placed()),
        }
    }

    /// Fails when `bytes`, described by `what`, holds any form of a strict
    /// marker, or of a placed marker outside what `placed` allows.
    fn assert_private(&self, what: &str, bytes: &[u8], placed: &Placed) {
        self.strict.assert_clean(what, bytes);
        match placed {
            Placed::Never => self.placed.assert_clean(what, bytes),
            Placed::Within(allowed) => self.placed.assert_clean(
                &format!("{what}, outside the paths it may name,"),
                &without(bytes, allowed),
            ),
        }
    }
}

#[test]
fn the_search_finds_a_marker_in_base64_at_any_offset_and_as_numbers() {
    let marker = marker();
    let engine = base64::engine::general_purpose::STANDARD;
    for prefix in ["", "x", "xy"] {
        let encoded = engine.encode(format!("{prefix}{marker}\n"));
        assert!(
            holds(encoded.as_bytes(), &[&marker]).is_some(),
            "{prefix:?}"
        );
    }
    let value = format!("\"\n }}{marker}");
    for json in [
        serde_json::to_vec(value.as_bytes()).unwrap(),
        serde_json::to_vec_pretty(value.as_bytes()).unwrap(),
    ] {
        assert!(holds(&json, &[&marker]).is_some());
    }
    assert!(holds(b"nothing here", &[&marker]).is_none());
    // At every alignment of the runs the search reads, at either end too.
    for offset in 0..2 * GRAM {
        let padding = "x".repeat(offset);
        for haystack in [
            format!("{padding}{marker}{padding}"),
            format!("{padding}{marker}"),
        ] {
            assert!(holds(haystack.as_bytes(), &[&marker]).is_some(), "{offset}");
        }
        let cut = format!("{padding}{}", &marker[..marker.len() - 1]);
        assert!(holds(cut.as_bytes(), &[&marker]).is_none(), "{offset}");
    }
}

#[test]
fn a_placed_marker_is_allowed_only_within_the_paths_named() {
    let marker = marker();
    let directory = format!("/tmp/home-{marker}");
    let allowed = vec![format!("{directory}/agent/AGENTS.md")];
    let named = format!(r#"{{"path":"{}"}}"#, allowed[0]);
    assert!(holds(&without(named.as_bytes(), &allowed), &[&marker]).is_none());
    for leak in [
        format!("{named} HOME={directory}"),
        format!("{named} {directory}/agent/other.md"),
    ] {
        assert!(holds(&without(leak.as_bytes(), &allowed), &[&marker]).is_some());
    }
    // An export read over the socket in chunks is searched decoded and
    // joined again.
    let engine = base64::engine::general_purpose::STANDARD;
    let (head, tail) = named.split_at(named.len() / 2);
    let stream = format!(
        "{}\n{}\n",
        json!({"type": "data", "data": {"offset": 0, "base64": engine.encode(head)}}),
        json!({"type": "data", "data": {"offset": 1, "base64": engine.encode(tail)}}),
    );
    let decoded = decode_transfers(stream.as_bytes());
    assert!(contains(&decoded, named.as_bytes()));
    assert!(holds(&without(&decoded, &allowed), &[&marker]).is_none());
}

struct Daemon(Option<Child>);

impl Daemon {
    /// Stops the daemon as a service manager would, with SIGTERM.
    fn stop(mut self) {
        let mut child = self.0.take().unwrap();
        let status = Process::new("/bin/kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let deadline = Instant::now() + DEADLINE;
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the daemon did not stop");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

type Environment = Vec<(String, String)>;

/// A temporary root with the state, config, home and working directories,
/// the fake Claude Code and Codex CLIs, and what the test captures.
struct Fixture {
    root: tempfile::TempDir,
    markers: Markers,
    /// The output of every CLI command except the refresh dry run.
    outputs: Mutex<Vec<(String, Vec<u8>)>>,
    /// The journal, its write-ahead log and its shared memory, read while
    /// the daemon runs, after each stage.
    live_pages: Mutex<Vec<(String, Vec<u8>)>>,
    /// The values the journal held then, the log's included.
    live_values: Mutex<Vec<(String, Vec<u8>)>>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("quip-privacy-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let markers = Markers::new();
        for name in [
            "work", "home", "bin", "tmp", "protocol", "exports", "logs", "config",
        ]
        .into_iter()
        .map(String::from)
        .chain(
            [
                ("home", &markers.home),
                ("bin", &markers.path),
                ("tmp", &markers.tmp),
                ("claude", &markers.claude),
                ("codex", &markers.codex),
                ("shell", &markers.shell),
                ("gone", &markers.shell),
            ]
            .map(|(name, marker)| format!("{name}-{marker}")),
        ) {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        std::fs::set_permissions(
            root.path().join("config"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let executable = |path: PathBuf, script: &str| {
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        for directory in ["bin".to_owned(), format!("bin-{}", markers.path)] {
            for (name, script) in [("claude", FAKE_CLAUDE), ("codex", FAKE_CODEX)] {
                executable(root.path().join(&directory).join(name), script);
            }
        }
        // A shell of its own, so its path holds a marker; a script rather
        // than a link keeps the marker in its canonical path too.
        for directory in ["shell", "gone"] {
            executable(
                root.path()
                    .join(format!("{directory}-{}", markers.shell))
                    .join("sh"),
                SHELL_SCRIPT,
            );
        }
        let fixture = Self {
            root,
            markers,
            outputs: Mutex::new(Vec::new()),
            live_pages: Mutex::new(Vec::new()),
            live_values: Mutex::new(Vec::new()),
        };
        for (directory, skill) in [
            (fixture.marked("home").join(".agents"), "privacy-home"),
            (fixture.marked("claude"), "privacy-claude"),
            (fixture.marked("codex"), "privacy-codex"),
        ] {
            let folder = directory.join("skills").join(skill);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                folder.join("SKILL.md"),
                format!("---\nname: {skill}\ndescription: A skill the privacy suite places.\n---\nNothing to do.\n"),
            )
            .unwrap();
        }
        // No explicit name. Discovery must keep the basename of HOME private.
        std::fs::write(
            fixture.marked("home").join("SKILL.md"),
            "---\ndescription: A skill at the captured root.\n---\nNothing to do.\n",
        )
        .unwrap();
        let agent = fixture
            .marked("home")
            .join(format!("agent-{}", fixture.markers.agent));
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(agent.join("AGENTS.md"), "Answer briefly.\n").unwrap();
        let prompts = fixture.marked("home").join("prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::write(prompts.join("privacy.md"), "Private template").unwrap();
        std::fs::create_dir_all(agent.join("prompts")).unwrap();
        std::fs::write(agent.join("prompts/privacy.md"), "A different template").unwrap();
        fixture.configure_probes();
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        std::fs::canonicalize(self.root.path().join(name)).unwrap()
    }

    /// The canonical path of the terminals' directory `name`, whose name
    /// holds its marker.
    fn marked(&self, name: &str) -> PathBuf {
        let marker = match name {
            "home" => &self.markers.home,
            "bin" => &self.markers.path,
            "tmp" => &self.markers.tmp,
            "claude" => &self.markers.claude,
            "codex" => &self.markers.codex,
            "shell" | "gone" => &self.markers.shell,
            _ => unreachable!("{name}"),
        };
        self.path(&format!("{name}-{marker}"))
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("state")
    }

    fn paths(&self) -> RuntimePaths {
        RuntimePaths::new(self.state(), self.root.path().join("config")).unwrap()
    }

    /// What the daemon has, with no marker.
    fn plain(&self) -> Environment {
        let path = |name: &str| self.path(name).to_str().unwrap().to_owned();
        vec![
            ("HOME".into(), path("home")),
            ("PATH".into(), format!("{}:/usr/bin:/bin", path("bin"))),
            ("TMPDIR".into(), path("tmp")),
        ]
    }

    /// The environment of a terminal whose snapshot is labelled `label` and
    /// whose marker variables hold `value`.
    fn terminal(&self, label: &str, value: &str) -> Environment {
        let marked = |name: &str| self.marked(name).to_str().unwrap().to_owned();
        vec![
            ("HOME".into(), marked("home")),
            ("PATH".into(), format!("{}:/usr/bin:/bin", marked("bin"))),
            ("TMPDIR".into(), marked("tmp")),
            ("SHELL".into(), format!("{}/sh", marked("shell"))),
            ("CLAUDE_CONFIG_DIR".into(), marked("claude")),
            ("CODEX_HOME".into(), marked("codex")),
            // Global instructions, under `HOME`.
            (
                compat::AGENT_DIR_VAR.into(),
                format!("~/agent-{}", self.markers.agent),
            ),
            ("QUIP_PRIVACY_MARKER".into(), value.into()),
            ("QUIP_PRIVACY_EXPECTED".into(), value.into()),
            ("QUIP_PRIVACY_SNAPSHOT".into(), label.into()),
            (
                "QUIP_PRIVACY_HOSTILE".into(),
                format!("\"\n }}{}", self.markers.tail),
            ),
            ("QUIP_PRIVACY_TAIL".into(), self.markers.tail.clone()),
            (self.markers.named(), value.into()),
        ]
    }

    /// `terminal` with `SHELL` set to `shell`.
    fn with_shell(terminal: &Environment, shell: &str) -> Environment {
        let mut terminal = terminal.clone();
        for (name, value) in &mut terminal {
            if name == "SHELL" {
                *value = shell.into();
            }
        }
        terminal
    }

    fn command(&self, environment: &Environment) -> Process {
        let mut command = Process::new(env!("CARGO_BIN_EXE_quip"));
        command
            .arg("--state-dir")
            .arg(self.state())
            .arg("--config-dir")
            .arg(self.root.path().join("config"))
            .current_dir(self.path("work"))
            .env_clear()
            .envs(environment.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null());
        command
    }

    /// Runs the CLI and keeps its output for the search.
    fn run(&self, environment: &Environment, arguments: &[&str]) -> Output {
        let output = self.command(environment).args(arguments).output().unwrap();
        let mut captured = output.stdout.clone();
        captured.extend_from_slice(&output.stderr);
        self.outputs
            .lock()
            .unwrap()
            .push((format!("quip {}", arguments.join(" ")), captured));
        output
    }

    fn json(&self, environment: &Environment, arguments: &[&str]) -> Value {
        let output = self.run(environment, arguments);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{arguments:?}: {error}: {output:?}"))
    }

    /// Starts `quip daemon run` with no marker in its environment and its
    /// standard output and error in `logs`. A new state directory must be
    /// empty, so they cannot be in its `logs`, where the service keeps them;
    /// the search covers both.
    fn daemon(&self, endpoint: &str) -> Daemon {
        let logs = self.root.path().join("logs");
        let mut daemon = Daemon(Some(
            self.command(&self.plain())
                .args(["daemon", "run", "--endpoint", endpoint])
                .stdout(std::fs::File::create(logs.join("service.stdout.log")).unwrap())
                .stderr(std::fs::File::create(logs.join("service.stderr.log")).unwrap())
                .spawn()
                .unwrap(),
        ));
        let socket = self.state().join("daemon.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&socket).is_err() {
            let exited = daemon.0.as_mut().unwrap().try_wait().unwrap();
            assert!(
                exited.is_none() && Instant::now() < deadline,
                "the daemon did not start ({exited:?}): {}",
                self.daemon_stderr()
            );
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    fn daemon_stderr(&self) -> String {
        std::fs::read_to_string(self.root.path().join("logs/service.stderr.log")).unwrap()
    }

    /// An MCP server and an extension whose `check` tool says whether the
    /// marker variables reached its process, and which record every
    /// protocol line they read and write in `protocol`.
    fn configure_probes(&self) {
        use quip_runtime::{
            Settings, SettingsStore,
            settings::{ExtensionSettings, McpServerSettings},
        };
        let protocol = self.path("protocol");
        let mcp = format!(
            r#"{PROBE_CHECK}
log='{log}'
send() {{ printf '%s\n' "$1" >> "$log.out"; printf '%s\n' "$1"; }}
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$log.in"
    field=${{line#*\"id\":}}
    id=${{field%%[!0-9]*}}
    case "$line" in
      *'"method":"initialize"'*)
        send "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"protocolVersion\":\"2025-11-25\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"probe\",\"version\":\"1\"}}}}}}";;
      *'"method":"tools/list"'*)
        send "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"tools\":[{{\"name\":\"check\",\"inputSchema\":{{\"type\":\"object\"}}}}]}}}}";;
      *'"method":"tools/call"'*)
        send "{{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"mcp-$verdict\"}}]}}}}";;
    esac
done
"#,
            log = protocol.join("mcp").display()
        );
        let extension = format!(
            r#"{PROBE_CHECK}
log='{log}'
send() {{ printf '%s\n' "$1" >> "$log.out"; printf '%s\n' "$1"; }}
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$log.in"
    field=${{line#*\"id\":}}
    id=${{field%%[!0-9]*}}
    case "$line" in
      *'"type":"hello"'*)
        send '{{"type":"hello","protocol":1,"extension":{{"name":"probe","version":"1"}},"capabilities":["tools"]}}';;
      *'"type":"describe"'*)
        send "{{\"type\":\"manifest\",\"id\":$id,\"manifest\":{{\"tools\":[{{\"name\":\"check\",\"description\":\"Check the environment.\",\"parameters\":{{\"type\":\"object\"}}}}]}}}}";;
      *'"type":"invoke_tool"'*)
        send "{{\"type\":\"tool_result\",\"id\":$id,\"output\":\"ext-$verdict\"}}";;
      *'"type":"shutdown"'*)
        exit 0;;
    esac
done
"#,
            log = protocol.join("extension").display()
        );
        let mut settings = Settings {
            prompt_paths: vec!["~/prompts".into()],
            ..Settings::default()
        };
        settings.skills.additional_dirs.push("~/".into());
        settings.mcp.servers.insert(
            "probe".into(),
            McpServerSettings::Stdio {
                enabled: true,
                executable: "/bin/sh".into(),
                args: vec!["-c".into(), mcp],
                cwd: protocol,
                inherit_environment: Some(vec![
                    "QUIP_PRIVACY_MARKER".into(),
                    "QUIP_PRIVACY_EXPECTED".into(),
                ]),
                connection_scope: Default::default(),
            },
        );
        let mut probe = ExtensionSettings::new("/bin/sh");
        probe.enabled = true;
        probe.args = vec!["-c".into(), extension];
        settings.extensions.insert("probe", probe);
        SettingsStore::open(self.root.path().join("config"))
            .unwrap()
            .initialize(settings)
            .unwrap();
    }

    fn snapshot_file(&self, id: EnvironmentId) -> PathBuf {
        self.state().join("environments").join(format!("{id}.json"))
    }

    /// Reads the journal's files as the running daemon left them, since
    /// stopping it moves the log into the database and empties it, and the
    /// journal's values through SQLite, which reads the log too.
    fn read_journal(&self, stage: &str) {
        let journal = self.state().join("journal.sqlite3");
        for suffix in ["", "-wal", "-shm"] {
            let path = self.state().join(format!("journal.sqlite3{suffix}"));
            let bytes = std::fs::read(&path).unwrap();
            self.live_pages
                .lock()
                .unwrap()
                .push((format!("{} after {stage}", path.display()), bytes));
        }
        let what = format!("a value in {} after {stage}", journal.display());
        self.live_values.lock().unwrap().extend(
            database_values(&journal)
                .into_iter()
                .map(|value| (what.clone(), value)),
        );
    }

    /// The journal backups taken before schema steps.
    fn backups(&self) -> BTreeSet<String> {
        std::fs::read_dir(self.state())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("journal.sqlite3.pre-v"))
            .collect()
    }
}

/// A request the fake model endpoint received.
struct Request {
    raw: Vec<u8>,
    body: Value,
}

#[derive(Default)]
struct Hold {
    held: bool,
    released: bool,
}

/// A fake chat-completions endpoint. It answers each request from what the
/// request holds and keeps every request's bytes.
struct Model {
    endpoint: String,
    requests: Arc<Mutex<Vec<Request>>>,
    hold: Arc<(Mutex<Hold>, Condvar)>,
    stop: Arc<AtomicBool>,
}

impl Model {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let model = Self {
            endpoint: format!(
                "http://{}/v1/chat/completions",
                listener.local_addr().unwrap()
            ),
            requests: Arc::default(),
            hold: Arc::default(),
            stop: Arc::default(),
        };
        let (requests, hold, stop) = (
            model.requests.clone(),
            model.hold.clone(),
            model.stop.clone(),
        );
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let (requests, hold) = (requests.clone(), hold.clone());
                        thread::spawn(move || answer(stream, &requests, &hold));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept failed: {error}"),
                }
            }
        });
        model
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// Waits until a request after the first `after` meets `found`.
    fn wait_until(&self, after: usize, what: &str, found: impl Fn(&Value) -> bool) {
        let deadline = Instant::now() + DEADLINE;
        while !self.requests.lock().unwrap()[after..]
            .iter()
            .any(|request| found(&request.body))
        {
            assert!(Instant::now() < deadline, "{what}: {}", self.summary());
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until a request after the first `after` holds `text` in its
    /// messages.
    fn wait_for(&self, after: usize, text: &str) {
        self.wait_until(after, &format!("no request holds {text:?}"), |body| {
            body["messages"].to_string().contains(text)
        });
    }

    /// Waits until the requests after the first `after` show `output` as
    /// a tool's output.
    fn wait_for_output(&self, after: usize, output: &str) {
        self.wait_until(after, &format!("no tool printed {output:?}"), |body| {
            body["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|message| message["role"] == "tool" && text_of(message).contains(output))
        });
    }

    /// Waits until no request arrived for half a second.
    fn wait_quiet(&self) {
        let deadline = Instant::now() + DEADLINE;
        let (mut seen, mut since) = (self.count(), Instant::now());
        while since.elapsed() < Duration::from_millis(500) {
            assert!(Instant::now() < deadline, "the model kept being asked");
            thread::sleep(Duration::from_millis(20));
            if self.count() != seen {
                (seen, since) = (self.count(), Instant::now());
            }
        }
    }

    fn wait_held(&self) {
        let (lock, changed) = &*self.hold;
        let state = lock.lock().unwrap();
        let (state, _) = changed
            .wait_timeout_while(state, DEADLINE, |state| !state.held)
            .unwrap();
        assert!(state.held, "no turn was held");
    }

    fn release(&self) {
        let (lock, changed) = &*self.hold;
        lock.lock().unwrap().released = true;
        changed.notify_all();
    }

    /// One line per request, for failure messages.
    fn summary(&self) -> String {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| {
                let messages = request.body["messages"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let last = messages.last().cloned().unwrap_or_default();
                let text: String = text_of(&last).chars().take(120).collect();
                format!(
                    "\n{} messages, last {}: {text}",
                    messages.len(),
                    last["role"]
                )
            })
            .collect()
    }
}

impl Drop for Model {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.release();
    }
}

fn text_of(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// What the fake model does with a request.
enum Step {
    Hold,
    Call(&'static str, Value, bool),
    Say(&'static str),
}

/// Reads the prompt, the last user message or, for an agent, whose task is
/// in its system prompt, the system message. The calls of the check made
/// since then say which comes next; Quip's own calls that deliver mail do
/// not count.
fn decide(body: &Value) -> Step {
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let anchor = messages
        .iter()
        .rposition(|message| message["role"] == "user")
        .unwrap_or(0);
    let Some(prompt) = messages.get(anchor).map(text_of) else {
        return Step::Say("Done.");
    };
    let after = &messages[anchor + 1..];
    if prompt.contains(HOLD) && after.is_empty() {
        return Step::Hold;
    }
    if prompt.contains(CHECK) {
        let offered: Vec<&str> = body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        let plan: Vec<(&'static str, Value)> = [
            ("bash", json!({"command": BASH_CHECK})),
            (MCP_TOOL, json!({})),
            (EXTENSION_TOOL, json!({})),
        ]
        .into_iter()
        .filter(|(name, _)| offered.contains(name))
        .collect();
        let made = after
            .iter()
            .flat_map(|message| message["tool_calls"].as_array().into_iter().flatten())
            .filter(|call| {
                plan.iter()
                    .any(|(name, _)| call["function"]["name"] == *name)
            })
            .count();
        if let Some((name, arguments)) = plan.into_iter().nth(made) {
            let reply = made == 0 && messages[anchor]["role"] == "user";
            return Step::Call(name, arguments, reply);
        }
    }
    Step::Say("Done.")
}

fn answer(mut stream: TcpStream, requests: &Mutex<Vec<Request>>, hold: &(Mutex<Hold>, Condvar)) {
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(DEADLINE)).unwrap();
    let mut reader = BufReader::new(&stream);
    let (mut raw, mut length) = (Vec::new(), 0);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        raw.extend_from_slice(line.as_bytes());
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    raw.extend_from_slice(&body);
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let step = decide(&body);
    requests.lock().unwrap().push(Request { raw, body });
    let event = |delta: Value, finish: &str| {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
        )
    };
    let events = match step {
        Step::Hold => {
            let (lock, changed) = hold;
            let mut state = lock.lock().unwrap();
            state.held = true;
            changed.notify_all();
            drop(
                changed
                    .wait_timeout_while(state, DEADLINE, |state| !state.released)
                    .unwrap(),
            );
            event(json!({"content": "Held."}), "stop")
        }
        Step::Call(name, arguments, reply) => {
            let mut delta = json!({"tool_calls": [{"index": 0, "id": "check", "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()}}]});
            if reply {
                delta["content"] = json!("I will check the environment.");
            }
            event(delta, "tool_calls")
        }
        Step::Say(text) => event(json!({"content": text}), "stop"),
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",
        events.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.shutdown(Shutdown::Write);
}

/// The bytes of one direction of one connection.
type Capture = Arc<Mutex<Vec<u8>>>;

/// Takes the daemon's socket path and passes each connection on to the
/// daemon, keeping the bytes of each direction.
struct Proxy {
    socket: PathBuf,
    upstream: PathBuf,
    stop: Arc<AtomicBool>,
    captured: Arc<Mutex<Vec<Capture>>>,
}

impl Proxy {
    fn interpose(state: &Path) -> Self {
        let socket = state.join("daemon.sock");
        let upstream = state.join("daemon-upstream.sock");
        std::fs::rename(&socket, &upstream).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let proxy = Self {
            socket,
            upstream: upstream.clone(),
            stop: Arc::default(),
            captured: Arc::default(),
        };
        let (stop, captured) = (proxy.stop.clone(), proxy.captured.clone());
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((client, _)) => {
                        client.set_nonblocking(false).unwrap();
                        let Ok(daemon) = UnixStream::connect(&upstream) else {
                            continue;
                        };
                        for (from, to) in [
                            (client.try_clone().unwrap(), daemon.try_clone().unwrap()),
                            (daemon, client),
                        ] {
                            let capture = Capture::default();
                            captured.lock().unwrap().push(capture.clone());
                            thread::spawn(move || pump(from, to, &capture));
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("proxy accept failed: {error}"),
                }
            }
        });
        proxy
    }

    /// Each direction of each connection so far.
    fn streams(&self) -> Vec<Vec<u8>> {
        self.captured
            .lock()
            .unwrap()
            .iter()
            .map(|capture| capture.lock().unwrap().clone())
            .collect()
    }

    /// Stops taking connections and gives the path back.
    fn remove(self) {
        self.stop.store(true, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(20));
        std::fs::remove_file(&self.socket).unwrap();
        let _ = std::fs::remove_file(&self.upstream);
    }
}

fn pump(mut from: UnixStream, mut to: UnixStream, capture: &Mutex<Vec<u8>>) {
    let mut chunk = [0u8; 64 * 1024];
    while let Ok(read @ 1..) = from.read(&mut chunk) {
        capture.lock().unwrap().extend_from_slice(&chunk[..read]);
        if to.write_all(&chunk[..read]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

/// The id of the session or run a CLI receipt holds.
fn receipt_id<T: serde::de::DeserializeOwned>(receipt: &Value) -> T {
    serde_json::from_value(receipt["data"]["result"]["data"]["id"].clone())
        .unwrap_or_else(|error| panic!("{error}: {receipt}"))
}

/// A request on a connection of its own, through the proxy.
async fn send(paths: &RuntimePaths, action: ClientAction) -> Result<ServerResult, RuntimeError> {
    Client::connect(paths).await.unwrap().request(action).await
}

async fn request(paths: &RuntimePaths, action: ClientAction) -> ServerResult {
    send(paths, action).await.unwrap()
}

async fn refusal(paths: &RuntimePaths, action: ClientAction) -> ProtocolError {
    match send(paths, action).await {
        Err(RuntimeError::Remote(error)) => error,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

async fn chat(paths: &RuntimePaths, id: SessionId) -> Session {
    let ServerResult::Session(session) =
        request(paths, ClientAction::GetSession { session_id: id }).await
    else {
        panic!("expected the chat");
    };
    session
}

/// Waits until `id` has no running or waiting turn.
async fn idle(paths: &RuntimePaths, id: SessionId) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let ServerResult::ActiveRun(run) =
            request(paths, ClientAction::GetActiveRun { session_id: id }).await
        else {
            panic!("expected the active run");
        };
        if !run.is_some_and(|run| matches!(run.state, RunState::Running | RunState::Waiting)) {
            return;
        }
        assert!(Instant::now() < deadline, "{id} stayed busy");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn finished(paths: &RuntimePaths, id: RunId) -> Run {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let ServerResult::Run(run) = request(paths, ClientAction::GetRun { run_id: id }).await
        else {
            panic!("expected the run");
        };
        if !matches!(run.state, RunState::Running | RunState::Waiting) {
            return run;
        }
        assert!(Instant::now() < deadline, "the run did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn agent(paths: &RuntimePaths, id: AgentId) -> AgentRecord {
    let ServerResult::Agent(record) = request(paths, ClientAction::GetAgent { agent_id: id }).await
    else {
        panic!("expected the agent");
    };
    *record
}

/// A first turn in `chat`, as a client sends it.
fn begin(chat: &Session) -> ClientAction {
    ClientAction::StartTurn(Box::new(CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: chat.id,
        branch_id: chat.active_branch,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "CHECK-ENV refused"),
        from_queue: None,
        supersede: None,
    })))
}

/// The chat, the daemon and the terminals the stages share.
struct Scene {
    fixture: Fixture,
    model: Model,
    paths: RuntimePaths,
    work: PathBuf,
    terminal_a: Environment,
    terminal_b: Environment,
    terminal_c: Environment,
    root: SessionId,
}

impl Scene {
    /// Prompts the root chat from `terminal` and waits for the turn.
    async fn turn(&self, terminal: &Environment, prompt: &str) {
        let receipt = self.fixture.json(
            terminal,
            &["session", "prompt", &self.root.to_string(), prompt],
        );
        let run = finished(&self.paths, receipt_id(&receipt)).await;
        assert_eq!(run.state, RunState::Completed, "{run:?}");
    }

    /// A new chat in `cwd` captured from terminal B.
    async fn new_chat(&self, cwd: &Path) -> Session {
        let receipt = self.fixture.json(
            &self.terminal_b,
            &["session", "new", "--cwd", cwd.to_str().unwrap()],
        );
        chat(&self.paths, receipt_id(&receipt)).await
    }
}

/// Turn 1 with snapshot A, the inspection commands, the dry run and the
/// refresh to snapshot B, and turn 2 with it. Returns snapshot A and the
/// dry run's output.
async fn turns_around_a_refresh(scene: &Scene) -> (EnvironmentId, Output) {
    let (fixture, model, paths) = (&scene.fixture, &scene.model, &scene.paths);
    let root = scene.root.to_string();
    let snapshot_a = chat(paths, scene.root).await.environment.unwrap();
    let start = model.count();
    scene
        .turn(&scene.terminal_a, "CHECK-ENV before the refresh")
        .await;
    for output in ["env-ok-a", "mcp-env-ok", "ext-env-ok"] {
        model.wait_for_output(start, output);
    }
    for arguments in [
        vec!["session", "show", &root],
        vec!["session", "list"],
        vec!["session", "history", &root],
        vec!["status"],
        vec!["events"],
    ] {
        fixture.json(&scene.terminal_a, &arguments);
    }
    // The doctor loads every root chat's snapshot.
    let doctor = fixture.run(&scene.terminal_a, &["doctor", "--json"]);
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["name"] == "environment_snapshots"),
        "{report}"
    );

    // The dry run names the variables terminal B would change.
    let dry = fixture
        .command(&scene.terminal_b)
        .args(["session", "refresh-env", &root, "--dry-run"])
        .output()
        .unwrap();
    assert!(dry.status.success(), "{dry:?}");
    let listed: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert!(
        listed["changed"]
            .as_array()
            .unwrap()
            .contains(&json!(fixture.markers.named())),
        "{listed}"
    );

    // The refresh takes the binding schema step, which backs the journal up.
    let backups = fixture.backups();
    fixture.json(&scene.terminal_b, &["session", "refresh-env", &root]);
    assert!(fixture.backups().len() > backups.len());
    assert_eq!(chat(paths, scene.root).await.environment_revision(), 2);
    // A client shows the chat and reads its events.
    let mut attached = Client::connect(paths).await.unwrap();
    let bound = attached
        .request(ClientAction::BindSession {
            session_id: scene.root,
        })
        .await
        .unwrap();
    assert!(
        matches!(bound, ServerResult::BoundSession { .. }),
        "{bound:?}"
    );
    attached
        .request(ClientAction::ReadEvents {
            after: 0,
            limit: 500,
        })
        .await
        .unwrap();
    drop(attached);

    let start = model.count();
    scene
        .turn(&scene.terminal_b, "CHECK-ENV after the refresh")
        .await;
    for output in ["env-ok-b", "mcp-env-ok", "ext-env-ok"] {
        model.wait_for_output(start, output);
    }
    (snapshot_a, dry)
}

/// The next attempt follows the answer with a controller reminder.
/// The reminder must carry no environment data from either terminal.
async fn a_goal_continues(scene: &Scene) {
    let root = scene.root.to_string();
    let start = scene.model.count();
    scene.fixture.json(
        &scene.terminal_b,
        &["goal", &root, "create", "CHECK-ENV as a goal"],
    );
    scene.model.wait_for(start, "CHECK-ENV as a goal");
    scene.model.wait_for_output(start, "env-ok-b");
    scene
        .model
        .wait_until(start, "the goal did not continue", |body| {
            matches!(body["messages"].as_array().map(Vec::as_slice),
                Some([.., answer, reminder])
                    if answer["role"] == "assistant" && text_of(answer) == "Done."
                        && reminder["role"] == "user" && text_of(reminder).starts_with("[Quip] This goal is still active."))
        });
    scene
        .fixture
        .json(&scene.terminal_b, &["goal", &root, "cancel"]);
    idle(&scene.paths, scene.root).await;
}

/// A child spawned while its parent's turn runs takes a snapshot of its
/// own, which is then deleted, and so is the parent's. When the turn ends,
/// the child pauses and its notice wakes the parent, which cannot take the
/// wake either, so the daemon logs it by chat and problem kind. Bound again
/// from terminal B, the parent reads the notice; bound again from terminal
/// C, the child runs its turn. Returns the daemon's log line.
async fn a_child_pauses_and_resumes(scene: &Scene) -> String {
    let (fixture, model, paths) = (&scene.fixture, &scene.model, &scene.paths);
    let root = scene.root.to_string();
    let start = model.count();
    let held = fixture.json(
        &scene.terminal_b,
        &["session", "prompt", &root, "HOLD-TURN for a child"],
    );
    model.wait_held();
    let spawned = fixture.json(
        &scene.terminal_b,
        &[
            "agents",
            &root,
            "spawn",
            "--workspace",
            "shared",
            "CHECK-ENV as a child",
        ],
    );
    let child: AgentId = serde_json::from_value(spawned["result"]["data"]["id"].clone())
        .unwrap_or_else(|error| panic!("{error}: {spawned}"));
    fixture.json(
        &scene.terminal_c,
        &["session", "refresh-env", &child.to_string()],
    );
    for id in [child, scene.root] {
        let snapshot = chat(paths, id).await.environment.unwrap();
        std::fs::remove_file(fixture.snapshot_file(snapshot)).unwrap();
    }
    model.release();
    let run = finished(paths, receipt_id(&held)).await;
    assert_eq!(run.state, RunState::Completed, "{run:?}");
    let deadline = Instant::now() + DEADLINE;
    while agent(paths, child).await.paused_by() != Some(PauseCause::Environment) {
        assert!(Instant::now() < deadline, "the child did not pause");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let logged = format!("quip: chat {root} cannot take the turn it was woken for");
    let deadline = Instant::now() + DEADLINE;
    while !fixture.daemon_stderr().contains(&logged) {
        assert!(Instant::now() < deadline, "{}", fixture.daemon_stderr());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    fixture.json(&scene.terminal_b, &["session", "refresh-env", &root]);
    model.wait_for(start, "its environment snapshot is missing");
    fixture.json(
        &scene.terminal_c,
        &["session", "refresh-env", &child.to_string()],
    );
    model.wait_for_output(start, "env-ok-c");
    // The parent hears that the child completed.
    model.wait_for(start, "completed its assignment");
    model.wait_quiet();
    idle(paths, scene.root).await;
    idle(paths, child).await;
    logged
}

/// Refusals with a typed detail: a chat whose snapshot is gone, one whose
/// directory is gone, a refresh from a terminal whose `SHELL` is not a file,
/// and a chat whose shell is gone, whose goal blocks instead.
async fn refusals_carry_typed_details(scene: &Scene) {
    let (fixture, paths) = (&scene.fixture, &scene.paths);
    let broken = scene.new_chat(&scene.work).await;
    std::fs::remove_file(fixture.snapshot_file(broken.environment.unwrap())).unwrap();
    let error = refusal(paths, begin(&broken)).await;
    assert!(
        matches!(
            error.detail,
            Some(ErrorDetail::EnvironmentUnavailable {
                problem: EnvironmentProblem::Missing,
                ..
            })
        ),
        "{error:?}"
    );
    let output = fixture.run(
        &scene.terminal_b,
        &["session", "prompt", &broken.id.to_string(), "CHECK-ENV"],
    );
    assert!(!output.status.success(), "{output:?}");

    let elsewhere = fixture.root.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let moved = scene
        .new_chat(&std::fs::canonicalize(&elsewhere).unwrap())
        .await;
    std::fs::remove_dir(&elsewhere).unwrap();
    let error = refusal(paths, begin(&moved)).await;
    assert!(
        matches!(
            error.detail,
            Some(ErrorDetail::MissingWorkingDirectory { .. })
        ),
        "{error:?}"
    );

    let no_shell = Fixture::with_shell(
        &scene.terminal_b,
        &format!("/nonexistent/{}/sh", fixture.markers.shell),
    );
    let output = fixture.run(
        &no_shell,
        &["session", "refresh-env", &scene.root.to_string()],
    );
    assert_eq!(output.status.code(), Some(3), "{output:?}");

    // A chat whose shell is gone by its first turn.
    let shell = fixture.marked("gone").join("sh");
    let gone = Fixture::with_shell(&scene.terminal_b, shell.to_str().unwrap());
    let receipt = fixture.json(
        &gone,
        &["session", "new", "--cwd", scene.work.to_str().unwrap()],
    );
    let shell_gone = chat(paths, receipt_id(&receipt)).await;
    std::fs::remove_file(&shell).unwrap();
    let error = refusal(paths, begin(&shell_gone)).await;
    assert!(
        matches!(
            error.detail,
            Some(ErrorDetail::EnvironmentUnavailable {
                problem: EnvironmentProblem::InvalidShell,
                ..
            })
        ),
        "{error:?}"
    );
    let id = shell_gone.id.to_string();
    let output = fixture.run(&gone, &["session", "prompt", &id, "CHECK-ENV"]);
    assert!(!output.status.success(), "{output:?}");
    // Its goal blocks with the refusal's message as the detail.
    fixture.json(&gone, &["goal", &id, "create", "CHECK-ENV without a shell"]);
    let deadline = Instant::now() + DEADLINE;
    loop {
        let ServerResult::Goal(Some(view)) = request(
            paths,
            ClientAction::GetGoal {
                session_id: shell_gone.id,
                goal_id: None,
            },
        )
        .await
        else {
            panic!("expected the goal");
        };
        let reason = view.reason.unwrap_or_default();
        if reason.contains("DependencyId(3)") {
            assert!(reason.contains("The captured SHELL"), "{reason}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the goal did not block: {reason}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    fixture.json(&gone, &["goal", &id, "status"]);
    fixture.json(&gone, &["goal", &id, "cancel"]);
}

/// Every regular file under `directory`, except under `skip`.
fn files(directory: &Path, skip: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let kind = std::fs::symlink_metadata(&path).unwrap().file_type();
        if path == skip {
            continue;
        } else if kind.is_dir() {
            files(&path, skip, found);
        } else if kind.is_file() {
            found.push(path);
        }
    }
}

/// Every text and blob value in every table of the SQLite database at
/// `path`, read through SQLite, so that a value split across pages is not
/// missed.
fn database_values(path: &Path) -> Vec<Vec<u8>> {
    use rusqlite::{OpenFlags, types::ValueRef};
    let database =
        rusqlite::Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let tables: Vec<String> = database
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(tables.iter().any(|table| table == "sessions"), "{tables:?}");
    let mut values = Vec::new();
    for table in tables {
        let mut statement = database
            .prepare(&format!("SELECT * FROM \"{table}\""))
            .unwrap();
        let columns = statement.column_count();
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for column in 0..columns {
                if let ValueRef::Text(bytes) | ValueRef::Blob(bytes) = row.get_ref(column).unwrap()
                {
                    values.push(bytes.to_vec());
                }
            }
        }
    }
    values
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshot_values_stay_in_the_snapshot_store() {
    let fixture = Fixture::new();
    let model = Model::start();
    let daemon = fixture.daemon(&model.endpoint);
    let proxy = Proxy::interpose(&fixture.state());
    let work = fixture.path("work");
    let terminal_a = fixture.terminal("a", &fixture.markers.a);
    let created = fixture.json(
        &terminal_a,
        &["session", "new", "--cwd", work.to_str().unwrap()],
    );
    let scene = Scene {
        paths: fixture.paths(),
        terminal_b: fixture.terminal("b", &fixture.markers.b),
        terminal_c: fixture.terminal("c", &fixture.markers.c),
        root: receipt_id(&created),
        terminal_a,
        work,
        model,
        fixture,
    };
    let (fixture, paths, root) = (&scene.fixture, &scene.paths, scene.root.to_string());

    let (snapshot_a, dry) = turns_around_a_refresh(&scene).await;
    fixture.read_journal("the refresh");
    a_goal_continues(&scene).await;
    fixture.read_journal("the goal");
    let logged = a_child_pauses_and_resumes(&scene).await;
    fixture.read_journal("the agent");
    refusals_carry_typed_details(&scene).await;
    fixture.read_journal("the refusals");
    // A client lists the chat's instruction files, as the reference
    // agent's start screen does.
    let ServerResult::SessionResources(resources) = request(
        paths,
        ClientAction::GetSessionResources {
            session_id: scene.root,
        },
    )
    .await
    else {
        panic!("expected the chat's resources");
    };
    const AGENT: &str = "quip-resource://agent/AGENTS.md";
    const SKILLS: &[&str] = &[
        "~/.agents/skills/privacy-home/SKILL.md",
        "quip-resource://codex/skills/privacy-codex/SKILL.md",
        "quip-resource://claude/skills/privacy-claude/SKILL.md",
        "~/SKILL.md",
    ];
    assert!(
        resources
            .skills
            .iter()
            .any(|skill| skill.path == "~/SKILL.md" && skill.name == "home-skill"),
        "{resources:?}"
    );
    assert_clean(
        "the resource inventory",
        &serde_json::to_vec(&resources).unwrap(),
        &fixture.markers.values(),
    );
    assert!(
        resources.instructions.iter().any(|path| path == AGENT),
        "{resources:?}"
    );
    for location in SKILLS {
        assert!(
            resources.skills.iter().any(|skill| skill.path == *location),
            "{resources:?}"
        );
    }
    assert!(
        resources
            .templates
            .iter()
            .any(|template| template.path == "quip-resource://agent/prompts/privacy.md")
    );
    assert!(
        resources.prompt_diagnostics.iter().any(|diagnostic| {
            diagnostic.collision.as_ref().is_some_and(|collision| {
                collision.winner_path == "quip-resource://agent/prompts/privacy.md"
                    && collision.loser_path == "~/prompts/privacy.md"
            })
        }),
        "{resources:?}"
    );
    let ServerResult::ExpandedPrompt(Some(expanded)) = request(
        paths,
        ClientAction::ExpandPromptTemplate {
            session_id: scene.root,
            input: "/skill:privacy-codex".into(),
            templates_only: false,
        },
    )
    .await
    else {
        panic!("expected the chat's skill");
    };
    assert!(expanded.contains(SKILLS[1]), "{expanded}");
    assert!(
        expanded.contains("References are relative to quip-resource://codex/skills/privacy-codex."),
        "{expanded}"
    );

    // Snapshot A, which no chat names since the refresh, is listed and
    // purged once it is old enough.
    std::fs::File::options()
        .write(true)
        .open(fixture.snapshot_file(snapshot_a))
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(2 * 60 * 60))
        .unwrap();
    fixture.json(&scene.terminal_b, &["env", "list"]);
    let planned = fixture.json(&scene.terminal_b, &["env", "purge", "--dry-run"]);
    assert_eq!(planned["deleted"], json!([snapshot_a]), "{planned}");
    let purged = fixture.json(&scene.terminal_b, &["env", "purge"]);
    assert_eq!(purged["deleted"], json!([snapshot_a]), "{purged}");
    assert!(!fixture.snapshot_file(snapshot_a).exists());

    let exports = fixture.path("exports");
    for name in ["chat.html", "chat.jsonl"] {
        let path = exports.join(name);
        let output = fixture.run(
            &scene.terminal_b,
            &["session", "export", &root, path.to_str().unwrap()],
        );
        assert!(output.status.success(), "{output:?}");
    }
    for target in ["claude", "codex"] {
        let output = fixture.run(
            &scene.terminal_b,
            &["session", "export", &root, "--to", target, "--yes"],
        );
        assert!(output.status.success(), "{output:?}");
    }

    let root_snapshot = chat(paths, scene.root).await.environment.unwrap();
    fixture.read_journal("the exports");
    daemon.stop();
    let streams = proxy.streams();
    proxy.remove();
    fixture.json(&scene.terminal_b, &["env", "list", "--offline"]);
    fixture.json(
        &scene.terminal_b,
        &["env", "purge", "--offline", "--dry-run"],
    );
    fixture.run(&scene.terminal_b, &["doctor", "--json"]);

    // Every surface was used.
    assert!(fixture.daemon_stderr().contains(&logged));
    for name in ["mcp.in", "mcp.out", "extension.in", "extension.out"] {
        let log = fixture.path("protocol").join(name);
        assert!(std::fs::metadata(&log).unwrap().len() > 0, "{name}");
    }
    for tag in [
        r#""type":"session_environment""#,
        r#""type":"environment_bound""#,
        r#""type":"environments""#,
        r#""type":"environment_list""#,
        r#""type":"environment_purge""#,
        r#""type":"bind_session""#,
        r#""type":"read_events""#,
        r#""kind":"environment_unavailable""#,
        r#""kind":"missing_working_directory""#,
        r#""problem":"invalid_shell""#,
    ] {
        assert!(
            streams
                .iter()
                .any(|stream| contains(stream, tag.as_bytes())),
            "nothing on the socket holds {tag}"
        );
    }

    // Prove that the paths were present in the model's requests, then
    // search every surface, including raw pages and decoded transfers.
    let markers = &fixture.markers;
    let requests = scene.model.requests.lock().unwrap();
    for path in SKILLS.iter().copied().chain([AGENT]) {
        assert!(
            requests
                .iter()
                .any(|request| contains(&request.raw, path.as_bytes())),
            "no model request names {path}"
        );
    }
    let mut written = Vec::new();
    files(
        &fixture.marked("claude").join("projects"),
        Path::new(""),
        &mut written,
    );
    files(
        &fixture.marked("codex").join("sessions"),
        Path::new(""),
        &mut written,
    );
    assert_eq!(written.len(), 2, "{written:?}");
    let written: Vec<String> = written
        .iter()
        .map(|path| path.to_str().unwrap().to_owned())
        .collect();
    let mut searched: Vec<(String, Vec<u8>, Placed)> = Vec::new();
    for request in requests.iter() {
        searched.push(("a model request".into(), request.raw.clone(), Placed::Never));
    }
    for stream in streams {
        let decoded = decode_transfers(&stream);
        let what = "bytes on the daemon's socket";
        searched.push((what.into(), stream, Placed::Never));
        searched.push((
            format!("{what}, transfers decoded,"),
            decoded,
            Placed::Never,
        ));
    }
    for (what, output) in fixture.outputs.lock().unwrap().iter() {
        let placed = if what.contains(" --to ") {
            Placed::Within(&written)
        } else {
            Placed::Never
        };
        searched.push((what.clone(), output.clone(), placed));
    }
    let state = fixture.path("state");
    let mut found = Vec::new();
    files(&fixture.path("."), &state.join("environments"), &mut found);
    let carries_context = [
        state.join("blobs"),
        fixture.path("exports"),
        fixture.marked("claude").join("projects"),
        fixture.marked("codex").join("sessions"),
    ];
    let mut databases = 0;
    for path in &found {
        let name = path.file_name().unwrap().to_string_lossy();
        searched.push((
            path.display().to_string(),
            std::fs::read(path).unwrap(),
            Placed::Never,
        ));
        if name == "journal.sqlite3" || name.starts_with("journal.sqlite3.pre-v") {
            databases += 1;
            for value in database_values(path) {
                searched.push((
                    format!("a value in {}", path.display()),
                    value,
                    Placed::Never,
                ));
            }
        }
    }
    assert!(databases >= 2, "the journal and its backup: {found:?}");
    for expected in [
        "chat.html",
        "chat.jsonl",
        "service.stderr.log",
        "binding.json",
    ] {
        assert!(
            found.iter().any(|path| path.ends_with(expected)),
            "{expected} was not searched: {found:?}"
        );
    }
    for directory in &carries_context {
        assert!(
            found.iter().any(|path| path.starts_with(directory)),
            "nothing in {} was searched: {found:?}",
            directory.display()
        );
    }
    let live_pages = fixture.live_pages.lock().unwrap();
    assert!(
        live_pages
            .iter()
            .any(|(what, bytes)| what.contains("journal.sqlite3-wal after") && !bytes.is_empty()),
        "no write-ahead log was read while the daemon ran"
    );
    for (what, bytes) in live_pages.iter() {
        searched.push((what.clone(), bytes.clone(), Placed::Never));
    }
    for (what, value) in fixture.live_values.lock().unwrap().iter() {
        searched.push((what.clone(), value.clone(), Placed::Never));
    }
    let searches = Searches::new(markers);
    for (what, bytes, placed) in &searched {
        searches.assert_private(what, bytes, placed);
    }
    let values = fixture.markers.values();
    assert_clean("the refresh dry run", &dry.stdout, &values);
    assert_clean("the refresh dry run", &dry.stderr, &values);

    // The snapshot store holds every marker, where the search finds it.
    let stored = std::fs::read(fixture.snapshot_file(root_snapshot)).unwrap();
    for marker in [
        fixture.markers.b.as_str(),
        &fixture.markers.tail,
        &fixture.markers.name,
        &fixture.markers.shell,
        &fixture.markers.home,
    ] {
        assert!(holds(&stored, &[marker]).is_some());
    }
}
