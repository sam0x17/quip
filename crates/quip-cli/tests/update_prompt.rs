//! The launch prompt of a crates.io install, end to end in a pseudo-terminal.
//! Each case links the test binary into a temporary Cargo root whose tracker
//! records a crates.io install of the running version, and writes a fresh
//! cache that offers the next patch release, so the background check never
//! runs. Every proxy variable names a local listener that records and drops
//! each request, so **Update now**'s confirmation request fails locally and
//! nothing reaches the network. A listening socket stands in for the daemon:
//! the chat enters the alternate screen without an answer.

// The print tests also use `drain`.
#[allow(dead_code)]
#[path = "support/pty.rs"]
mod pty;

use pty::terminal;
use std::{
    fs,
    io::{BufRead, BufReader},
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
    _listener: UnixListener,
    checked_at: u64,
    proxy: String,
    /// The first line of each request the proxy dropped.
    proxied: Arc<Mutex<Vec<String>>>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("quip-update-prompt-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .unwrap();
        let state = tempfile::Builder::new()
            .prefix("quip-up-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(state.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let listener = UnixListener::bind(state.path().join("daemon.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        fs::write(state.path().join("binding.json"), "{}").unwrap();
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
            _listener: listener,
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
            .env_remove("QUIP_UPDATED_FROM")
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

    /// A `cargo` that logs its arguments, then fails with `status` or
    /// installs `installed` and records `next()` in the root's tracker.
    fn fake_cargo(&self, outcome: Result<&Path, u8>) {
        let log = self.root.path().join("cargo.log");
        let action = match outcome {
            Err(status) => format!("exit {status}"),
            Ok(installed) => format!(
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
        let path = self.fake_bin().join("cargo");
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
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
    fn start(mut command: Command) -> Self {
        use rustix::fs::{OFlags, fcntl_setfl};
        let (controller, terminal) = terminal();
        let size = rustix::termios::Winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        rustix::termios::tcsetwinsize(&terminal, size).unwrap();
        command
            .stdin(Stdio::from(terminal.try_clone().unwrap()))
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
fn opted_out_unbound_and_updated_launches_do_not_ask() {
    let fixture = Fixture::new();
    for (name, value) in [
        ("QUIP_NO_UPDATE_CHECK", "1"),
        ("CI", "true"),
        ("QUIP_UPDATED_FROM", "0.0.1"),
    ] {
        let mut command = fixture.command();
        command.env(name, value);
        let mut session = Session::start(command);
        session.wait_for(ALTERNATE_SCREEN);
        assert!(!session.text().contains("Update available"), "{name}");
    }
    // A state directory no daemon has bound gets no update files.
    fs::remove_file(fixture.state.path().join("binding.json")).unwrap();
    fs::remove_dir_all(fixture.state.path().join("release-update")).unwrap();
    let mut session = Session::start(fixture.command());
    session.wait_for(ALTERNATE_SCREEN);
    drop(session);
    assert!(!fixture.state.path().join("release-update").exists());
    assert!(fixture.proxied().is_empty());
}

#[test]
fn a_failed_build_changes_nothing_and_enter_opens_the_chat() {
    let fixture = Fixture::new();
    fixture.fake_cargo(Err(101));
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

#[test]
fn update_now_builds_installs_and_continues_on_the_new_binary() {
    let fixture = Fixture::new();
    // The "new release": it answers --version as the next release and
    // otherwise records how it was started and runs the real client.
    let installed = fixture.root.path().join("next-quip");
    let started = fixture.root.path().join("updated-from");
    fs::write(
        &installed,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'quip {next}'; exit 0; fi\nprintf '%s' \"$QUIP_UPDATED_FROM\" > '{started}'\nexec '{real}' \"$@\"\n",
            next = next(),
            started = started.display(),
            real = env!("CARGO_BIN_EXE_quip"),
        ),
    )
    .unwrap();
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.fake_cargo(Ok(&installed));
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
    let target = &calls[0][5];
    let root = fixture.cargo_root().canonicalize().unwrap();
    assert_eq!(calls[1][3], root.display().to_string());
    assert_eq!(&calls[1][5], target, "the second pass reuses the build");
    assert_eq!(calls[0][6..], calls[1][6..]);
    assert_eq!(calls[1].last().unwrap(), &format!("quip-cli@{}", next()));
    assert_eq!(fs::read_to_string(&started).unwrap(), VERSION);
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
