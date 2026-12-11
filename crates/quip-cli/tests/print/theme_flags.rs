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

/// The startup listing counts the two missing `--theme` paths, and after
/// Ctrl+O `[Theme conflicts]` lists each, in order and relative to the
/// working directory, but not a broken theme that `--no-themes` keeps from
/// loading, and draws in the warning color of the upstream `light` theme,
/// `#8f6802`, which `--use-theme light` selects.
#[test]
fn a_terminal_launch_loads_and_applies_the_theme_flags() {
    use rustix::fs::{OFlags, fcntl_setfl};
    const MISSING: &str = "theme path does not exist";
    let fixture = Fixture::new();
    let root = fixture.directory.path().to_owned();
    std::fs::create_dir_all(root.join("config/themes")).unwrap();
    std::fs::write(root.join("config/themes/broken.json"), "{").unwrap();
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
        .current_dir(&root)
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env_remove("TMUX")
        .env("QUIP_NO_UPDATE_CHECK", "1")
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
    // The daemon never answers: the client times out its display profile
    // request and draws its header anyway.
    let child = ChildGuard(Some(command.spawn().unwrap()));
    drop(command);
    fcntl_setfl(&controller, OFlags::RDWR | OFlags::NONBLOCK).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut output = Vec::new();
    let mut buffer = [0; 4096];
    let text = |output: &[u8]| String::from_utf8_lossy(output).into_owned();
    let mut read_until = |output: &mut Vec<u8>, done: &dyn Fn(&str) -> bool| {
        while !done(&text(output)) {
            assert!(
                Instant::now() < deadline,
                "no theme conflicts: {:?}",
                text(output)
            );
            match rustix::io::read(&controller, &mut buffer) {
                Ok(count) if count > 0 => output.extend_from_slice(&buffer[..count]),
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    };
    read_until(&mut output, &|screen| {
        screen.contains("2 problems loading themes")
    });
    assert!(!text(&output).contains(MISSING));
    // Ctrl+O lists them.
    rustix::io::write(&controller, b"\x0f").unwrap();
    read_until(&mut output, &|screen| screen.matches(MISSING).count() >= 2);
    drop(child);
    drop(terminal);
    let screen = text(&output);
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
