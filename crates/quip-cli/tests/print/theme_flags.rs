//! `--theme`, `--use-theme` and `--no-themes`: the upstream error for a
//! `--use-theme` without a theme name stops before anything starts, print
//! mode ignores the flags, and a terminal launch loads and applies them.

use super::*;
use crate::pty::terminal;

const NO_NAME: &str = "Error: --use-theme requires a theme name\n";

#[test]
fn a_use_theme_without_a_theme_name_stops_with_the_upstream_text_without_a_daemon() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path().join("missing-state");
    let config = directory.path().join("missing-config");
    let thinking = "Warning: Invalid thinking level \"bogus\". Valid values: off, minimal, low, medium, high, xhigh, max\n";
    for (flags, expected) in [
        (&["--use-theme"][..], NO_NAME.to_owned()),
        // Print mode ignores the flags but not their errors, as in upstream.
        (&["--print", "--use-theme", "", "hello"], NO_NAME.to_owned()),
        (
            &["--use-theme", "dark", "resume", "--use-theme"],
            NO_NAME.to_owned(),
        ),
        // A following flag is not the name, and the diagnostics keep the upstream
        // form and command-line order, across `resume` too.
        (
            &["--thinking", "bogus", "--use-theme", "--no-themes"],
            format!("{thinking}{NO_NAME}"),
        ),
        (
            &["--use-theme", "--thinking", "bogus"],
            format!("{NO_NAME}{thinking}"),
        ),
        (
            &[
                "--use-theme",
                "resume",
                "--thinking",
                "bogus",
                "--use-theme",
            ],
            format!("{NO_NAME}{thinking}{NO_NAME}"),
        ),
    ] {
        let output = ProcessCommand::new(env!("CARGO_BIN_EXE_quip"))
            .env_remove("HOME")
            .stdin(Stdio::null())
            .arg("--state-dir")
            .arg(&state)
            .arg("--config-dir")
            .arg(&config)
            .args(flags)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{flags:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(String::from_utf8(output.stderr).unwrap(), expected);
    }
    assert!(!state.exists() && !config.exists());
}

#[test]
fn print_mode_ignores_the_theme_flags() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command.args([
        "--print",
        "--theme",
        "missing.json",
        "--use-theme",
        "nosuch",
        "--no-themes",
        "--session",
        &fixture.session.id.to_string(),
        "test input",
    ]);
    let server = std::thread::spawn(move || {
        let (mut stream, run, _) = fixture.handshake();
        let request = read(&mut stream);
        assert_events(&request);
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![
                node(
                    &run,
                    12,
                    NodePayload::Message(Message::text(Role::Assistant, "done")),
                ),
                ended(&run, 13, RunState::Completed),
            ]),
        );
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"done\n");
    assert!(output.stderr.is_empty());
}

/// A terminal chat in the fixture's directory, launched with `--use-theme light`
/// and two `--theme` paths that do not exist, on a 120x50 pseudo-terminal, with
/// `environment` set. The daemon never answers: the client times out its display
/// profile request and draws its header anyway.
struct Launch {
    controller: std::os::fd::OwnedFd,
    // macOS discards unread output when the last terminal descriptor closes.
    _terminal: std::os::fd::OwnedFd,
    _child: ChildGuard,
    output: Vec<u8>,
    deadline: Instant,
}

impl Launch {
    fn start(fixture: &Fixture, environment: &[(&str, &str)]) -> Self {
        use rustix::fs::{OFlags, fcntl_setfl};
        let root = fixture.directory.path();
        let (controller, terminal) = terminal();
        // Ctrl+O shows an empty fullscreen chat from its header, whose full help
        // takes about twenty rows, so the screen is tall enough to hold the
        // section below it.
        let size = rustix::termios::Winsize {
            ws_row: 50,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        rustix::termios::tcsetwinsize(&terminal, size).unwrap();
        let mut command = fixture.base_command();
        command
            .current_dir(root)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env_remove("TMUX")
            .env("QUIP_NO_UPDATE_CHECK", "1")
            .envs(environment.iter().copied())
            .args([
                "--use-theme",
                "light",
                "--no-themes",
                "--theme",
                "missing.json",
                "--theme",
                "absent",
            ])
            .stdin(Stdio::from(terminal.try_clone().unwrap()))
            .stdout(Stdio::from(terminal.try_clone().unwrap()))
            .stderr(Stdio::null());
        let child = ChildGuard(Some(command.spawn().unwrap()));
        drop(command);
        fcntl_setfl(&controller, OFlags::RDWR | OFlags::NONBLOCK).unwrap();
        Self {
            controller,
            _terminal: terminal,
            _child: child,
            output: Vec::new(),
            deadline: Instant::now() + Duration::from_secs(20),
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }

    /// Reads until `done` holds for everything written so far.
    fn read_until(&mut self, what: &str, done: impl Fn(&str) -> bool) {
        let mut buffer = [0; 4096];
        while !done(&self.text()) {
            assert!(
                Instant::now() < self.deadline,
                "no {what}: {:?}",
                self.text()
            );
            match rustix::io::read(&self.controller, &mut buffer) {
                Ok(count) if count > 0 => self.output.extend_from_slice(&buffer[..count]),
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }
}

/// The startup listing counts the two missing `--theme` paths, and after
/// Ctrl+O `[Theme conflicts]` lists each, in order and relative to the
/// working directory, but not a broken theme that `--no-themes` keeps from
/// loading, and draws in the warning color of the upstream `light` theme,
/// `#8f6802`, which `--use-theme light` selects.
#[test]
fn a_terminal_launch_loads_and_applies_the_theme_flags() {
    const MISSING: &str = "theme path does not exist";
    let fixture = Fixture::new();
    let root = fixture.directory.path().to_owned();
    std::fs::create_dir_all(root.join("config/themes")).unwrap();
    std::fs::write(root.join("config/themes/broken.json"), "{").unwrap();
    let mut launch = Launch::start(&fixture, &[]);
    launch.read_until("theme conflicts", |screen| {
        screen.contains("2 problems loading themes")
    });
    assert!(!launch.text().contains(MISSING));
    // Ctrl+O lists them.
    rustix::io::write(&launch.controller, b"\x0f").unwrap();
    launch.read_until("theme conflicts", |screen| {
        screen.matches(MISSING).count() >= 2
    });
    let screen = launch.text();
    drop(launch);
    // The paths follow the working directory, which the system may name
    // through a symlink, so only its own name is compared.
    let name = root.file_name().unwrap().to_str().unwrap();
    let missing = screen
        .find(&format!("{name}/missing.json"))
        .expect("the first --theme path");
    let absent = screen
        .find(&format!("{name}/absent"))
        .expect("the second --theme path");
    assert!(missing < absent, "{screen:?}");
    assert!(screen.contains("[Theme conflicts]"));
    assert!(!screen.contains("broken.json"), "{screen:?}");
    assert!(screen.contains("38;2;143;104;2"), "{screen:?}");
}

/// `QUIP_TRUE_COLOR=0` draws the theme from the 256-color palette in a
/// terminal that says it has 24-bit color, and `[ui.terminal] true_color`
/// in the settings wins over that variable.
#[test]
fn the_true_color_override_and_setting_choose_the_color_depth_before_the_first_frame() {
    let fixture = Fixture::new();
    let mut launch = Launch::start(&fixture, &[("QUIP_TRUE_COLOR", "0")]);
    launch.read_until("theme conflicts", |screen| {
        screen.contains("2 problems loading themes")
    });
    let screen = launch.text();
    drop(launch);
    assert!(!screen.contains("38;2;"), "{screen:?}");
    assert!(screen.contains("38;5;"), "{screen:?}");

    // Settings storage must be private.
    use std::os::unix::fs::PermissionsExt;
    let config = fixture.directory.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o700)).unwrap();
    let file = config.join("settings.toml");
    std::fs::write(
        &file,
        "schema_version = 1\nrevision = 0\n\n[execution]\nmode = \"journal_only\"\n\n\
         [ui.terminal]\ntrue_color = true\n",
    )
    .unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut launch = Launch::start(&fixture, &[("QUIP_TRUE_COLOR", "0")]);
    launch.read_until("theme conflicts", |screen| {
        screen.contains("2 problems loading themes")
    });
    let screen = launch.text();
    drop(launch);
    assert!(screen.contains("38;2;143;104;2"), "{screen:?}");
}
