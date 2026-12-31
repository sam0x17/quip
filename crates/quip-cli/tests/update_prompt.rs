//! The launch prompt of a crates.io install, end to end in a pseudo-terminal.
//! Each case links the test binary into a temporary Cargo root whose tracker
//! records a crates.io install of the running version, and writes a fresh
//! cache that offers the next patch release, so the background check never
//! runs. Every proxy variable names a local listener that records and drops
//! each request, so **Update now**'s confirmation request fails locally and
//! nothing reaches the network. A listening socket stands in for the daemon:
//! the chat enters the alternate screen without an answer. The one case with
//! `--models` answers the model catalog request that comes before the prompt.

// The print tests also use `drain`.
#[allow(dead_code)]
#[path = "support/pty.rs"]
mod pty;

use pty::terminal;
use quip_types::{
    ChatModel, ChatModelCatalog, ClientAction, ClientRequest, PROTOCOL_VERSION, ServerResponse,
    ServerResult,
};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    os::{
        fd::OwnedFd,
        unix::{fs::PermissionsExt, net::UnixListener},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const ALTERNATE_SCREEN: &str = "\u{1b}[?1049h";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Longer than the prompt's 300 ms guard against keys typed ahead.
const SETTLE: Duration = Duration::from_millis(500);

/// The patch release after the running one.
fn next() -> String {
    let core = VERSION.split(['-', '+']).next().unwrap();
    let mut parts: Vec<u64> = core.split('.').map(|part| part.parse().unwrap()).collect();
    parts[2] += 1;
    format!("{}.{}.{}", parts[0], parts[1], parts[2])
}

/// Writes an executable script through a child `sh`, so this process never
/// holds it open for writing. A descriptor opened here would be copied into
/// any process another test thread is starting at that moment, and Linux
/// refuses to execute a file that is open for writing anywhere ("Text file
/// busy").
fn write_executable(path: &Path, script: &str) {
    use std::io::Write;
    let mut writer = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(writer.wait().unwrap().success());
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

struct Fixture {
    /// Holds the Cargo root, beside the test binary so a hard link works.
    root: tempfile::TempDir,
    /// The state directory, short enough for a socket path.
    state: tempfile::TempDir,
    listener: UnixListener,
    checked_at: u64,
    proxy: String,
    /// The first line of each request the proxy dropped.
    proxied: Arc<Mutex<Vec<String>>>,
}

impl Fixture {
    fn new() -> Self {
        Self::create(false)
    }

    fn create(bind_profile: bool) -> Self {
        let root = tempfile::Builder::new()
            .prefix("quip-update-prompt-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .unwrap();
        let state = tempfile::Builder::new()
            .prefix("quip-up-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(state.path(), fs::Permissions::from_mode(0o700)).unwrap();
        if bind_profile {
            let paths =
                quip_runtime::RuntimePaths::new(state.path(), root.path().join("config")).unwrap();
            drop(quip_runtime::StateGuard::acquire(&paths).unwrap());
        } else {
            fs::write(state.path().join("binding.json"), "{}").unwrap();
        }
        let listener = UnixListener::bind(state.path().join("daemon.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = proxy.local_addr().unwrap();
        let proxied = Arc::new(Mutex::new(Vec::new()));
        let requests = proxied.clone();
        std::thread::spawn(move || {
            for stream in proxy.incoming() {
                let mut line = String::new();
                if let Ok(stream) = stream {
                    let _ = BufReader::new(stream).read_line(&mut line);
                    requests.lock().unwrap().push(line.trim_end().to_owned());
                }
            }
        });
        let fixture = Self {
            root,
            state,
            listener,
            checked_at: now_ms(),
            proxy: format!("http://{address}"),
            proxied,
        };
        let bin = fixture.cargo_root().join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(fixture.fake_bin()).unwrap();
        if fs::hard_link(env!("CARGO_BIN_EXE_quip"), bin.join("quip")).is_err() {
            fs::copy(env!("CARGO_BIN_EXE_quip"), bin.join("quip")).unwrap();
        }
        fs::write(
            fixture.cargo_root().join(".crates2.json"),
            tracker(VERSION, "sparse+https://index.crates.io/"),
        )
        .unwrap();
        let cache = fixture.state.path().join("release-update");
        fs::create_dir(&cache).unwrap();
        fs::write(
            cache.join("check.json"),
            serde_json::json!({
                "version": 1,
                "checked_at_ms": fixture.checked_at,
                "attempted_at_ms": fixture.checked_at,
                "releases": [{ "version": VERSION }, { "version": next() }],
            })
            .to_string(),
        )
        .unwrap();
        fixture
    }

    /// Make the cache a day old, so a launch that checks would ask the
    /// index at once. It still offers the next release.
    fn make_due(&self) {
        let path = self.state.path().join("release-update/check.json");
        let mut cache = self.cache();
        let old = self.checked_at - 2 * 24 * 60 * 60 * 1000;
        cache["checked_at_ms"] = old.into();
        cache["attempted_at_ms"] = old.into();
        fs::write(path, cache.to_string()).unwrap();
    }

    fn cargo_root(&self) -> PathBuf {
        self.root.path().join("cargo")
    }

    fn fake_bin(&self) -> PathBuf {
        self.root.path().join("fake-bin")
    }

    fn cache(&self) -> serde_json::Value {
        let path = self.state.path().join("release-update/check.json");
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(self.cargo_root().join("bin/quip"));
        command
            .current_dir(self.root.path())
            .env_remove("HOME")
            .env_remove("CARGO_HOME")
            .env_remove("QUIP_NO_UPDATE_CHECK")
            .env_remove("CI")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.fake_bin().display()),
            )
            .arg("--state-dir")
            .arg(self.state.path())
            .arg("--config-dir")
            .arg(self.root.path().join("config"));
        for proxy in [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            command.env(proxy, &self.proxy);
        }
        command
    }

    /// A `cargo` that logs its arguments, then acts.
    fn fake_cargo(&self, cargo: Cargo) {
        let log = self.root.path().join("cargo.log");
        let action = match cargo {
            Cargo::Fails(status) => format!("exit {status}"),
            Cargo::Stalls(stall) => format!("exec '{}'", stall.display()),
            Cargo::Installs(installed) => format!(
                r#"root=""; previous=""
for argument in "$@"; do
  if [ "$previous" = "--root" ]; then root="$argument"; fi
  previous="$argument"
done
mkdir -p "$root/bin"
cp '{installed}' "$root/bin/.quip-new"
mv "$root/bin/.quip-new" "$root/bin/quip"
printf '%s' '{tracker}' > "$root/.crates2.json""#,
                installed = installed.display(),
                tracker = tracker(&next(), "sparse+https://index.crates.io/"),
            ),
        };
        let script = format!(
            "#!/bin/sh\nfor argument in \"$@\"; do printf '%s\\n' \"$argument\"; done >> '{log}'\necho --- >> '{log}'\n{action}\n",
            log = log.display()
        );
        write_executable(&self.fake_bin().join("cargo"), &script);
    }

    fn proxied(&self) -> Vec<String> {
        self.proxied.lock().unwrap().clone()
    }

    /// Each Cargo invocation's arguments.
    fn cargo_calls(&self) -> Vec<Vec<String>> {
        let log = fs::read_to_string(self.root.path().join("cargo.log")).unwrap_or_default();
        log.split_terminator("---\n")
            .map(|call| call.lines().map(str::to_owned).collect())
            .collect()
    }
}

enum Cargo<'a> {
    Fails(u8),
    /// Runs this script, which does not return.
    Stalls(&'a Path),
    /// Installs this file and records `next()` in the root's tracker.
    Installs(&'a Path),
}

fn tracker(version: &str, source: &str) -> String {
    serde_json::json!({
        "installs": {
            format!("quip-cli {version} ({source})"): {
                "bins": ["quip"], "profile": "release", "features": [],
                "all_features": false, "no_default_features": false,
            }
        }
    })
    .to_string()
}

/// A terminal client and the controlling side of its pseudo-terminal.
struct Session {
    child: Option<Child>,
    controller: OwnedFd,
    _terminal: OwnedFd,
    output: Vec<u8>,
}

impl Session {
    fn start(command: Command) -> Self {
        Self::spawn(command, false)
    }

    /// With `piped_input`, stdin is empty and not a terminal; stdout and
    /// stderr still are.
    fn spawn(mut command: Command, piped_input: bool) -> Self {
        use rustix::fs::{OFlags, fcntl_setfl};
        let (controller, terminal) = terminal();
        let size = rustix::termios::Winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        rustix::termios::tcsetwinsize(&terminal, size).unwrap();
        let input = if piped_input {
            Stdio::null()
        } else {
            Stdio::from(terminal.try_clone().unwrap())
        };
        command
            .stdin(input)
            .stdout(Stdio::from(terminal.try_clone().unwrap()))
            .stderr(Stdio::from(terminal.try_clone().unwrap()));
        fcntl_setfl(&controller, OFlags::RDWR | OFlags::NONBLOCK).unwrap();
        let child = command.spawn().unwrap();
        Self {
            child: Some(child),
            controller,
            _terminal: terminal,
            output: Vec::new(),
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }

    fn read(&mut self) -> bool {
        let mut buffer = [0; 4096];
        match rustix::io::read(&self.controller, &mut buffer) {
            Ok(count) if count > 0 => {
                self.output.extend_from_slice(&buffer[..count]);
                true
            }
            _ => false,
        }
    }

    fn wait_for_build_time(&mut self, minimum: u32) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(seconds) = self
                .text()
                .rsplit(" elapsed · ETA ~")
                .skip(1)
                .filter_map(|s| s.rsplit_once("  0:")?.1.parse::<u32>().ok())
                .find(|&seconds| seconds >= minimum)
            {
                return seconds;
            }
            assert!(Instant::now() < deadline, "build timer stopped");
            self.read();
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for(&mut self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.text().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "no {needle:?} in the terminal: {:?}",
                self.text()
            );
            if !self.read() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn type_keys(&self, keys: &str) {
        rustix::io::write(&self.controller, keys.as_bytes()).unwrap();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn prompt_title() -> String {
    format!("Update available: Quip {VERSION} -> {}", next())
}

#[test]
fn not_now_opens_the_chat_and_ignores_keys_typed_before_the_prompt() {
    let fixture = Fixture::new();
    let before = fixture.cache();
    let mut session = Session::start(fixture.command());
    // A quick second Enter after `quip` must not choose Update now.
    session.type_keys("\r");
    session.wait_for(&prompt_title());
    session.wait_for("Skip this version");
    std::thread::sleep(SETTLE);
    session.type_keys("2");
    session.wait_for(ALTERNATE_SCREEN);
    assert!(!session.text().contains("Updating Quip"));
    assert_eq!(fixture.cache(), before);
    assert!(fixture.cargo_calls().is_empty());
    assert!(fixture.proxied().is_empty());
}

#[test]
fn skip_this_version_is_remembered() {
    let fixture = Fixture::new();
    let mut session = Session::start(fixture.command());
    session.wait_for("Skip this version");
    std::thread::sleep(SETTLE);
    session.type_keys("3");
    session.wait_for(ALTERNATE_SCREEN);
    drop(session);
    let cache = fixture.cache();
    assert_eq!(cache["skipped"], next());
    assert_eq!(cache["attempted_at_ms"], fixture.checked_at);

    let mut session = Session::start(fixture.command());
    session.wait_for(ALTERNATE_SCREEN);
    assert!(!session.text().contains("Update available"));
    assert!(fixture.proxied().is_empty());
}

#[test]
fn offline_skips_the_check_and_prompt_for_only_one_launch() {
    let fixture = Fixture::new();
    let fresh = fixture.cache();
    fixture.make_due();
    let before = fixture.cache();
    let mut command = fixture.command();
    command.arg("--offline");
    let mut session = Session::start(command);
    session.wait_for(ALTERNATE_SCREEN);
    assert!(!session.text().contains("Update available"));
    drop(session);
    assert_eq!(fixture.cache(), before);
    assert!(fixture.proxied().is_empty());
    assert!(fixture.cargo_calls().is_empty());

    // Use a fresh cache so the ordinary launch needs no network check.
    fs::write(
        fixture.state.path().join("release-update/check.json"),
        fresh.to_string(),
    )
    .unwrap();
    let mut session = Session::start(fixture.command());
    session.wait_for(&prompt_title());
    assert!(fixture.proxied().is_empty());
}

#[test]
fn opted_out_unbound_and_updated_launches_do_not_ask() {
    let fixture = Fixture::new();
    for (name, value) in [("QUIP_NO_UPDATE_CHECK", "1"), ("CI", "true")] {
        let mut command = fixture.command();
        command.env(name, value);
        let mut session = Session::start(command);
        session.wait_for(ALTERNATE_SCREEN);
        assert!(!session.text().contains("Update available"), "{name}");
    }
    // The process Update now started.
    let mut command = fixture.command();
    command.args(["--updated-from", "0.0.1"]);
    let mut session = Session::start(command);
    session.wait_for(ALTERNATE_SCREEN);
    assert!(!session.text().contains("Update available"));
    drop(session);
    // A state directory no daemon has bound gets no update files.
    fs::remove_file(fixture.state.path().join("binding.json")).unwrap();
    fs::remove_dir_all(fixture.state.path().join("release-update")).unwrap();
    let mut session = Session::start(fixture.command());
    session.wait_for(ALTERNATE_SCREEN);
    drop(session);
    assert!(!fixture.state.path().join("release-update").exists());
    assert!(fixture.proxied().is_empty());
}

/// Print mode never asks or checks, whether `-p` is given in a terminal or
/// the input is piped. The cache is due, so a launch that checked would ask
/// the index at once; each client waits for the daemon meanwhile.
#[test]
fn print_mode_never_asks_or_checks() {
    let fixture = Fixture::new();
    fixture.make_due();
    let before = fixture.cache();
    for piped_input in [false, true] {
        let mut command = fixture.command();
        command.args(["-p", "hello"]);
        let mut session = Session::spawn(command, piped_input);
        std::thread::sleep(Duration::from_secs(1));
        while session.read() {}
        let child = session.child.as_mut().unwrap();
        assert!(child.try_wait().unwrap().is_none(), "{:?}", session.text());
        assert!(!session.text().contains("Update available"));
    }
    assert_eq!(fixture.cache(), before);
    assert!(fixture.proxied().is_empty());
}

/// `quip update` on a crates.io install asks the index at once; the periodic
/// `--automatic` run and a staged binary never do. Without HOME the latter
/// stop before the Git updater does anything.
#[test]
fn quip_update_checks_crates_io_only_when_asked() {
    let fixture = Fixture::new();
    let before = fixture.cache();
    let digest = "0".repeat(64);
    for arguments in [
        &["update", "--automatic", "--wait"][..],
        &[
            "update",
            "--from-binary",
            "/nonexistent/quip",
            "--sha256",
            &digest,
        ],
    ] {
        let output = fixture.command().args(arguments).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("HOME is unset"), "{arguments:?}: {stderr}");
    }
    assert_eq!(fixture.cache(), before);
    assert!(fixture.proxied().is_empty());
    let output = fixture.command().arg("update").output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("could not check crates.io for a newer Quip"),
        "{stderr}"
    );
    assert!(fixture.cache()["last_error"].is_string());
    assert_eq!(fixture.proxied(), ["CONNECT index.crates.io:443 HTTP/1.1"]);
    assert!(fixture.cargo_calls().is_empty());
}

#[test]
fn the_connected_update_helper_checks_now_without_selecting_a_chat() {
    let fixture = Fixture::create(true);
    let id = quip_types::CommandId::new();
    let mut child = fixture
        .command()
        .arg("__connect")
        .env("QUIP_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let request = serde_json::json!({
        "manual_update_v1": id,
        "socket": fixture.state.path().canonicalize().unwrap().join("daemon.sock"),
    });
    serde_json::to_writer(child.stdin.take().unwrap(), &request).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = std::str::from_utf8(&output.stdout).unwrap();
    let reply: serde_json::Value =
        serde_json::from_str(text.strip_prefix("QUIP_MANUAL_UPDATE_1 ").unwrap()).unwrap();
    // Even with a fresh cache and startup checks disabled the worker
    // attempts discovery. The proxy drops it, so no build can run.
    assert_eq!(fixture.proxied(), ["CONNECT index.crates.io:443 HTTP/1.1"]);
    assert_eq!(reply, serde_json::json!({"id":id, "outcome":"failed"}));
    assert!(fixture.cargo_calls().is_empty());
    assert!(matches!(fixture.listener.accept(),Err(e) if e.kind()==std::io::ErrorKind::WouldBlock));
}

#[test]
fn a_failed_build_changes_nothing_and_enter_opens_the_chat() {
    let fixture = Fixture::new();
    fixture.fake_cargo(Cargo::Fails(101));
    // A build an install killed by SIGHUP left behind.
    let left = fixture.state.path().join("release-update/build-left");
    fs::create_dir_all(left.join("target/release")).unwrap();
    let tracker = fs::read(fixture.cargo_root().join(".crates2.json")).unwrap();
    let launcher = fs::read(fixture.cargo_root().join("bin/quip")).unwrap();
    let mut session = Session::start(fixture.command());
    session.wait_for("Skip this version");
    std::thread::sleep(SETTLE);
    session.type_keys("1");
    session.wait_for(&format!(
        "Update failed: cargo install exited with status 101. Quip {VERSION} is unchanged."
    ));
    session.wait_for("Press Enter to open the chat");
    std::thread::sleep(SETTLE);
    session.type_keys("\r");
    session.wait_for(ALTERNATE_SCREEN);
    drop(session);

    let calls = fixture.cargo_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let build = PathBuf::from(&calls[0][3]);
    assert_eq!(
        calls[0],
        [
            "install".to_owned(),
            "--locked".into(),
            "--root".into(),
            build.display().to_string(),
            "--target-dir".into(),
            build.with_file_name("target").display().to_string(),
            "--profile".into(),
            "release".into(),
            format!("quip-cli@{}", next()),
        ]
    );
    assert!(build.starts_with(fixture.state.path().canonicalize().unwrap()));
    assert!(!build.parent().unwrap().exists(), "the build is removed");
    assert!(!left.exists(), "the build left behind is removed");
    assert_eq!(
        fs::read(fixture.cargo_root().join(".crates2.json")).unwrap(),
        tracker
    );
    assert_eq!(
        fs::read(fixture.cargo_root().join("bin/quip")).unwrap(),
        launcher
    );
    let cache = fixture.cache();
    assert_eq!(cache["attempted_at_ms"], fixture.checked_at);
    assert!(cache.get("skipped").is_none());
    // Update now asked the index once whether the release was still out.
    assert_eq!(fixture.proxied(), ["CONNECT index.crates.io:443 HTTP/1.1"]);
}

/// Ctrl-C, sent to Quip and Cargo together as a terminal sends it, cancels
/// the update while Cargo builds and while the new binary is checked, and
/// changes nothing.
#[test]
fn ctrl_c_during_the_build_or_the_check_cancels_the_update() {
    use rustix::process::{Pid, Signal, kill_process_group};
    use std::os::unix::process::CommandExt;
    let fixture = Fixture::new();
    let stalled = fixture.root.path().join("stalled");
    let stall = fixture.root.path().join("stall");
    write_executable(
        &stall,
        &format!("#!/bin/sh\ntouch '{}'\nexec sleep 30\n", stalled.display()),
    );
    let tracker = fs::read(fixture.cargo_root().join(".crates2.json")).unwrap();
    let launcher = fs::read(fixture.cargo_root().join("bin/quip")).unwrap();
    // The build stalls; then the build installs a binary whose --version
    // stalls.
    for cargo in [Cargo::Stalls(&stall), Cargo::Installs(&stall)] {
        fixture.fake_cargo(cargo);
        let mut command = fixture.command();
        command.process_group(0);
        let mut session = Session::start(command);
        session.wait_for("Skip this version");
        std::thread::sleep(SETTLE);
        session.type_keys("1");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !stalled.exists() {
            assert!(Instant::now() < deadline, "{:?}", session.text());
            session.read();
            std::thread::sleep(Duration::from_millis(10));
        }
        fs::remove_file(&stalled).unwrap();
        let mut child = session.child.take().unwrap();
        let group = Pid::from_raw(child.id() as i32).unwrap();
        kill_process_group(group, Signal::INT).unwrap();
        session.wait_for(&format!("Update cancelled. Quip {VERSION} is unchanged."));
        assert_eq!(child.wait().unwrap().code(), Some(130));
        assert!(!session.text().contains("Update failed"));
        assert!(
            !fixture
                .state
                .path()
                .join("update-release-times.json")
                .exists()
        );
    }
    assert_eq!(fixture.cargo_calls().len(), 2);
    assert_eq!(
        fs::read(fixture.cargo_root().join(".crates2.json")).unwrap(),
        tracker
    );
    assert_eq!(
        fs::read(fixture.cargo_root().join("bin/quip")).unwrap(),
        launcher
    );
    let builds = fs::read_dir(fixture.state.path().join("release-update"))
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().starts_with("build-")
        })
        .count();
    assert_eq!(builds, 0, "the builds are removed");
}

/// Ctrl-C can make Cargo emit a final diagnostic larger than the pipe.
#[test]
fn a_cancelled_update_still_drains_the_build_output() {
    use rustix::process::{Pid, Signal, kill_process};
    let fixture = Fixture::new();
    let stall = fixture.root.path().join("stall");
    write_executable(
        &stall,
        r#"#!/bin/sh
trap 'printf "%131072s" ""; echo final-diagnostic; exit 130' INT
echo build-started
i=0
while [ "$i" -lt 500 ]; do sleep 0.05; i=$((i+1)); done
"#,
    );
    fixture.fake_cargo(Cargo::Stalls(&stall));
    let mut session = Session::start(fixture.command());
    session.wait_for("Skip this version");
    std::thread::sleep(SETTLE);
    session.type_keys("1");
    session.wait_for("build-started");
    // Signal only Quip. It forwards the interruption to the build.
    let updater = Pid::from_raw(session.child.as_ref().unwrap().id() as i32).unwrap();
    kill_process(updater, Signal::INT).unwrap();
    session.wait_for("final-diagnostic");
    session.wait_for("Update cancelled.");
    assert_eq!(
        session.child.take().unwrap().wait().unwrap().code(),
        Some(130)
    );
    assert_eq!(fixture.cargo_calls().len(), 1);
}

#[test]
fn update_now_builds_installs_and_continues_on_the_new_binary() {
    let fixture = Fixture::new();
    // The "new release": it answers --version as the next release built
    // from crates.io, without a Git checkout, and otherwise records its
    // arguments and runs the real client with them.
    let installed = fixture.root.path().join("next-quip");
    let started = fixture.root.path().join("started-with");
    write_executable(
        &installed,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'quip {next} (unknown)'; exit 0; fi\nprintf '%s\\n' \"$@\" > '{started}'\nexec '{real}' \"$@\"\n",
            next = next(),
            started = started.display(),
            real = env!("CARGO_BIN_EXE_quip"),
        ),
    );
    fixture.fake_cargo(Cargo::Installs(&installed));
    let mut session = Session::start(fixture.command());
    session.wait_for("Skip this version");
    std::thread::sleep(SETTLE);
    session.type_keys("1");
    session.wait_for(&format!("Updating Quip {VERSION} -> {}", next()));
    session.wait_for(&format!(
        "Quip {} is installed. Restart your Quip daemon to use it.",
        next()
    ));
    session.wait_for(ALTERNATE_SCREEN);
    drop(session);

    let calls = fixture.cargo_calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    // The offline install pass must not skew the build estimate.
    let samples: Vec<Duration> = serde_json::from_slice(
        &fs::read(fixture.state.path().join("update-release-times.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(samples.len(), 1);
    assert!(!samples[0].is_zero());
    let target = &calls[0][5];
    let root = fixture.cargo_root().canonicalize().unwrap();
    // The second pass installs the same build over the launcher, offline.
    let mut install = calls[0].clone();
    install[3] = root.display().to_string();
    install.insert(2, "--offline".into());
    assert_eq!(calls[1], install);
    assert_eq!(calls[1].last().unwrap(), &format!("quip-cli@{}", next()));
    // The new release runs with the original arguments after the marker
    // that keeps it from asking.
    let state = fixture.state.path().display().to_string();
    let config = fixture.root.path().join("config").display().to_string();
    assert_eq!(
        fs::read_to_string(&started)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            "--updated-from",
            VERSION,
            "--state-dir",
            &state,
            "--config-dir",
            &config
        ]
    );
    let tracker: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join(".crates2.json")).unwrap()).unwrap();
    assert!(
        tracker["installs"]
            .as_object()
            .unwrap()
            .contains_key(&format!(
                "quip-cli {} (sparse+https://index.crates.io/)",
                next()
            ))
    );
    assert_eq!(
        fs::read(root.join("bin/quip")).unwrap(),
        fs::read(&installed).unwrap()
    );
    assert!(!Path::new(target).exists(), "the build is removed");
    assert_eq!(fixture.proxied(), ["CONNECT index.crates.io:443 HTTP/1.1"]);
}

/// Reply to one launch request before the terminal starts.
fn serve_request(listener: &UnixListener, reply: impl FnOnce(ClientAction) -> ServerResult) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "no launch request");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("{error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).unwrap();
    let request: ClientRequest = serde_json::from_str(&line).unwrap();
    let response = ServerResponse {
        version: PROTOCOL_VERSION,
        request_id: request.request_id,
        result: Ok(reply(request.action)),
    };
    serde_json::to_writer(stream.get_mut(), &response).unwrap();
    stream.get_mut().write_all(b"\n").unwrap();
}

fn serve_catalog(listener: &UnixListener) {
    serve_request(listener, |action| {
        assert!(matches!(action, ClientAction::ListChatModels));
        let catalog = ChatModelCatalog {
            models: vec![ChatModel {
                id: "standard".into(),
                name: "standard".into(),
                provider: "oMLX".into(),
                ..ChatModel::default()
            }],
            default_model: None,
        };
        ServerResult::ChatModelCatalog(catalog)
    });
}

/// Ctrl-C at the prompt leaves Quip before the chat starts, so a launch
/// warning the chat would have shown prints as Quip exits.
#[test]
fn ctrl_c_at_the_prompt_prints_the_launch_warnings_before_exiting() {
    let fixture = Fixture::new();
    let listener = fixture.listener.try_clone().unwrap();
    let daemon = std::thread::spawn(move || serve_catalog(&listener));
    let mut command = fixture.command();
    command.args(["--models", "nomatch*"]);
    let mut session = Session::start(command);
    session.wait_for("Skip this version");
    daemon.join().unwrap();
    let warning = "No models match pattern \"nomatch*\"";
    assert!(!session.text().contains(warning), "{:?}", session.text());
    std::thread::sleep(SETTLE);
    session.type_keys("\u{3}");
    session.wait_for(warning);
    let mut child = session.child.take().unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(130));
    while session.read() {}
    let text = session.text();
    assert!(!text.contains(ALTERNATE_SCREEN), "{text:?}");
    assert_eq!(text.matches(warning).count(), 1, "{text:?}");
    assert!(fixture.cargo_calls().is_empty());
    assert!(fixture.proxied().is_empty());
}

/// Once the prompt has listened for Ctrl-C, a press no longer ends the
/// process by itself. A `--session` launch that the user lets go on with
/// **Not now** and that then waits for a daemon an update has stopped
/// still ends on Ctrl-C, with exit 130, instead of waiting out the
/// update's patience.
#[test]
fn ctrl_c_ends_a_wait_for_the_daemon_after_the_prompt() {
    use rustix::process::{Pid, Signal, kill_process_group};
    use std::os::unix::process::CommandExt;
    let fixture = Fixture::new();
    // No daemon listens, and an update is replacing it.
    fs::remove_file(fixture.state.path().join("daemon.sock")).unwrap();
    let config = fixture.root.path().join("config");
    let service = config.join("service");
    fs::create_dir_all(&service).unwrap();
    // The settings store reads only a private configuration directory.
    for directory in [&config, &service] {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(
        service.join("update.json"),
        serde_json::json!({"candidate": {"executable": service.join("bin/quip")}}).to_string(),
    )
    .unwrap();
    let mut command = fixture.command();
    command
        .args(["--session", "3f2a9c1e-0000-4000-8000-000000000000"])
        .process_group(0);
    let mut session = Session::start(command);
    session.wait_for("Skip this version");
    std::thread::sleep(SETTLE);
    session.type_keys("2");
    session.wait_for("quip: Updating Quip…");
    let mut child = session.child.take().unwrap();
    let group = Pid::from_raw(child.id() as i32).unwrap();
    kill_process_group(group, Signal::INT).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("Ctrl-C did not end the wait: {:?}", session.text());
        }
        session.read();
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(130), "{:?}", session.text());
    while session.read() {}
    assert!(
        session
            .text()
            .contains("quip: interrupted while waiting for the Quip daemon"),
        "{:?}",
        session.text()
    );
    assert!(fixture.cargo_calls().is_empty());
}

/// A manual caller sees the already confirmed update, including output
/// from before it joined. Neither watching nor closing a watcher authorizes
/// a second installation.
#[test]
fn a_manual_update_follows_the_prompt_build_and_its_failure() {
    let fixture = Fixture::new();
    let config = fixture.root.path().join("config");
    fs::create_dir_all(&config).unwrap();
    // A non-private config disables the release check, even without settings.
    fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        fixture.state.path().join("binding.json"),
        serde_json::json!({
            "version": 1, "application":"quip",
            "state": fixture.state.path().canonicalize().unwrap(),
            "config": config.canonicalize().unwrap(),
        })
        .to_string(),
    )
    .unwrap();
    let release = fixture.root.path().join("release");
    let stall = fixture.root.path().join("stall");
    write_executable(
        &stall,
        &format!(
            "#!/bin/sh\necho compiling-fixture >&2\ni=0\nwhile [ ! -e '{}' ] && [ \"$i\" -lt 500 ]; do sleep 0.05; i=$((i+1)); done\necho last-build-line\nexit 101\n",
            release.display()
        ),
    );
    fixture.fake_cargo(Cargo::Stalls(&stall));
    let mut owner = fixture.command();
    owner.env("TERM", "xterm-256color");
    let mut install = Session::start(owner);
    install.wait_for("Skip this version");
    std::thread::sleep(SETTLE);
    install.type_keys("1");
    install.wait_for("compiling-fixture");
    install.wait_for("elapsed · ETA ~");
    // Wait through a full second of quiet Cargo before joining.
    install.wait_for_build_time(1);
    let watch = || {
        let mut command = fixture.command();
        command.env("TERM", "xterm-256color").arg("update");
        let mut terminal = Session::start(command);
        terminal.wait_for(&format!("Updating Quip {VERSION} -> {}", next()));
        terminal.wait_for("compiling-fixture");
        terminal.wait_for("elapsed · ETA ~");
        assert!(
            terminal
                .child
                .as_mut()
                .unwrap()
                .try_wait()
                .unwrap()
                .is_none()
        );
        terminal
    };
    drop(watch());
    let mut observer = watch();
    let joined = observer.wait_for_build_time(1);
    observer.wait_for_build_time(joined + 1);
    install.wait_for_build_time(joined + 1);
    assert!(
        install
            .child
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_none()
    );
    fs::write(&release, b"").unwrap();
    let failure = "Update failed: cargo install exited with status 101";
    for terminal in [&mut observer, &mut install] {
        terminal.wait_for("last-build-line");
        terminal.wait_for(failure);
        assert_eq!(terminal.text().matches("compiling-fixture").count(), 1);
    }
    assert!(!observer.child.take().unwrap().wait().unwrap().success());
    assert_eq!(fixture.cargo_calls().len(), 1);
    assert!(
        !fixture
            .state
            .path()
            .join("update-release-times.json")
            .exists()
    );
    assert_eq!(fixture.proxied().len(), 1);

    // The prompt is still waiting for Enter. It must no longer hold
    // either lock while the user reads the first failure.
    assert!(
        install
            .child
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_none()
    );
    for path in ["release-update/install.lock", "update-watch.lock"] {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(fixture.state.path().join(path))
            .unwrap();
        lock.try_lock().unwrap();
    }
}

#[test]
fn terminal_launch_maintains_only_enabled_installed_companions() {
    use std::os::unix::fs::MetadataExt;
    let fixture = Fixture::new();
    let home = fixture.root.path().canonicalize().unwrap();
    let config = home.join("config");
    fs::create_dir(&config).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
    let command = || {
        let mut command = fixture.command();
        command
            .env("HOME", &home)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME");
        command
    };
    let launch = |args: &[&str]| {
        // Repeated launches share a nonblocking stub daemon. Drain stale
        // connections before exercising the next launch.
        while fixture.listener.accept().is_ok() {}
        let mut command = command();
        command.arg("--offline").args(args);
        let mut session = Session::start(command);
        if args.contains(&"--no-skills") {
            serve_request(&fixture.listener, |action| {
                assert!(
                    matches!(action, ClientAction::SetLaunchResources(launch) if launch.no_skills)
                );
                ServerResult::LaunchResourcesSet
            });
        }
        session.wait_for(ALTERNATE_SCREEN);
    };
    let manage = |action: &str| {
        let output = command()
            .args(["skills", "companion", action, "claude"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    let claude = home.join(".claude");
    let codex = home.join(".codex");
    let claude_skill = "skills/import-quip-to-claude/SKILL.md";
    let codex_skill = "skills/import-quip-to-codex/SKILL.md";
    launch(&[]);
    assert!(!claude.exists() && !codex.exists());
    fs::create_dir(&claude).unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o700)).unwrap();
    launch(&["--no-skills"]);
    assert!(!claude.join("skills").exists());
    launch(&[]);
    let file = claude.join(claude_skill);
    let first = file.metadata().unwrap();
    assert!(!codex.exists());
    fs::create_dir(&codex).unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o500)).unwrap();
    launch(&[]);
    let readonly = !codex.join(codex_skill).exists();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o700)).unwrap();
    if !rustix::process::geteuid().is_root() {
        assert!(readonly);
    }
    launch(&[]);
    assert!(codex.join(codex_skill).is_file());
    assert_eq!(first.ino(), file.metadata().unwrap().ino());

    manage("remove");
    launch(&[]);
    assert!(!file.exists());
    assert!(codex.join(codex_skill).is_file());
    manage("install");
    assert!(file.is_file());
    assert!(fixture.proxied().is_empty());
}

#[test]
fn companion_refresh_in_shared_profiles_respects_target_choice_and_opt_out() {
    use quip_runtime::settings::{Settings, SettingsStore};
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let home = fixture.root.path().canonicalize().unwrap();
    let config = home.join("config");
    let shared = home.join("shared profile");
    for dir in [&config, &shared] {
        fs::create_dir(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let command = || {
        let mut command = fixture.command();
        command
            .env("HOME", &home)
            .env("CLAUDE_CONFIG_DIR", &shared)
            .env("CODEX_HOME", &shared);
        command
    };
    let launch = || {
        while fixture.listener.accept().is_ok() {}
        let mut cmd = command();
        cmd.arg("--offline");
        let mut session = Session::start(cmd);
        session.wait_for(ALTERNATE_SCREEN);
    };
    let manage = |args: &[&str]| {
        command()
            .args(["skills", "companion"])
            .args(args)
            .output()
            .unwrap()
    };
    let check_settings = |claude: bool, disabled: &[&str]| {
        let mut settings = Settings::default();
        settings.skills.claude = claude;
        settings.skills.disabled_skills = disabled.iter().map(|name| name.to_string()).collect();
        let file = config.join("settings.toml");
        if file.exists() {
            fs::remove_file(file).unwrap();
        }
        SettingsStore::open(&config)
            .unwrap()
            .initialize(settings)
            .unwrap();
    };
    let skills = shared.join("skills");
    let claude = skills.join("import-quip-to-claude/SKILL.md");
    let codex = skills.join("import-quip-to-codex/SKILL.md");
    check_settings(false, &["import-quip-to-codex"]);
    launch();
    assert!(!skills.exists());

    check_settings(true, &["import-quip-to-codex"]);
    launch();
    let original = fs::read_to_string(&claude).unwrap();
    assert!(original.contains("--to claude"));
    assert!(!codex.exists());
    check_settings(true, &[]);
    launch();
    assert_eq!(fs::read_to_string(&claude).unwrap(), original);
    assert!(fs::read_to_string(&codex).unwrap().contains("--to codex"));
    let status = manage(&["status"]);
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).contains("first eligible foreground"));

    // Even a different Quip config must honor removal in a shared profile.
    assert!(manage(&["remove", "claude"]).status.success());
    let first = home.join("original config");
    fs::rename(&config, &first).unwrap();
    fs::create_dir(&config).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
    launch();
    assert!(!claude.exists() && codex.exists());
    assert!(!config.join("disable-claude-companion").exists());
    fs::rename(&config, home.join("secondary config")).unwrap();
    fs::rename(&first, &config).unwrap();

    // Failed reinstallation through a link must retain both preferences.
    let untouched = home.join("other");
    fs::create_dir(&untouched).unwrap();
    let folder = claude.parent().unwrap();
    symlink(&untouched, folder).unwrap();
    assert!(!manage(&["install", "claude"]).status.success());
    assert_eq!(fs::read_link(folder).unwrap(), untouched);
    assert_eq!(fs::read_dir(&untouched).unwrap().count(), 0);
    fs::remove_file(folder).unwrap();
    launch();
    assert!(!claude.exists());
    assert!(manage(&["install", "claude"]).status.success());
    assert_eq!(fs::read_to_string(claude).unwrap(), original);
    assert!(codex.exists());
    assert!(fixture.proxied().is_empty());
}

#[test]
fn companion_install_accepts_a_private_tmp_profile_and_rejects_hidden_links() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    // On Darwin /tmp is a system alias. A symlink below it is still forbidden.
    let config = fixture.root.path().join("config");
    fs::create_dir(&config).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let profile = temp.path().join("profile");
    fs::create_dir(&profile).unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o700)).unwrap();
    let install = |root: &Path| {
        fixture
            .command()
            .env("HOME", temp.path())
            .env("CODEX_HOME", root)
            .args(["skills", "companion", "install", "codex"])
            .output()
            .unwrap()
    };
    let alias = temp.path().join("redirect");
    symlink(&profile, &alias).unwrap();
    assert!(!install(&alias).status.success());
    assert!(!profile.join("skills").exists());
    let result = install(&profile);
    assert!(result.status.success(), "{result:?}");
    let file = profile.join("skills/import-quip-to-codex/SKILL.md");
    assert!(file.is_file());
    let existing = fs::read(&file).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();
    assert!(!install(&profile).status.success());
    assert_eq!(fs::read(file).unwrap(), existing);
}
