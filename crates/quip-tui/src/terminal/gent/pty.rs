//! Exercise the actual terminal handoff in a fresh session. The test runner
//! never changes its own terminal or gives the fixture access to its stdin.
use super::*;
use rustix::{
    fs::{Mode, OFlags, fcntl_getfl, fcntl_setfl, open},
    io::{Errno, FdFlags, fcntl_setfd, ioctl_fionread},
    process::{self, WaitOptions},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{Winsize, tcsetwinsize},
};
use std::{env, fs, os::unix::fs::PermissionsExt, time::Instant};

const FIXTURE: &str = "QUIP_GENT_PTY_FIXTURE";
const PASTE: &[u8] = b"\x1b[200~synthetic-paste\x1b[201~\n";

#[test]
fn private_handoff_flushes_input_reaps_and_restores() {
    let controller = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    fcntl_setfd(&controller, FdFlags::CLOEXEC).unwrap();
    grantpt(&controller).unwrap();
    unlockpt(&controller).unwrap();
    let tty = open(
        ptsname(&controller, Vec::new()).unwrap().as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    tcsetwinsize(
        &tty,
        Winsize {
            ws_row: 40,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();
    fcntl_setfl(
        &controller,
        fcntl_getfl(&controller).unwrap() | OFlags::NONBLOCK,
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let module = module_path!().split_once("::").unwrap().1;
    let mut child = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::handoff_fixture"),
            "--ignored",
            "--nocapture",
        ])
        .env_clear()
        .env(FIXTURE, "1")
        .current_dir(home.path())
        .stdin(tty.try_clone().unwrap())
        .stdout(tty.try_clone().unwrap())
        .stderr(tty.try_clone().unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut output = Vec::new();
    let mut sent = false;
    let mut armed = false;
    let mut at_helper = false;
    let mut partial = false;
    let mut reports = 0;
    let mut continued = false;
    let mut withheld = false;
    let mut late = false;
    let mut resumed = false;
    let status = loop {
        let status = child.try_wait().unwrap();
        let mut bytes = [0; 4096];
        loop {
            match rustix::io::read(&controller, &mut bytes[..]) {
                Ok(0) | Err(Errno::AGAIN | Errno::IO) => break,
                Ok(n) => output.extend_from_slice(&bytes[..n]),
                Err(err) => panic!("reading test PTY failed with {err}"),
            }
        }
        if let Some(status) = status {
            break status;
        }
        if !sent && String::from_utf8_lossy(&output).contains("<waiting>") {
            assert_eq!(rustix::io::write(&controller, PASTE).unwrap(), PASTE.len());
            sent = true;
        }
        let seen = String::from_utf8_lossy(&output);
        if !armed && seen.contains("<arm-reader>") {
            // All three keys arrive before the child sees the resize signal.
            assert_eq!(rustix::io::write(&controller, b"\x1b[21~kj").unwrap(), 7);
            armed = true;
        }
        if !at_helper && seen.contains("<enter-in-helper>") {
            rustix::io::write(&controller, b"fixture-only\n").unwrap();
            at_helper = true;
        }
        if !partial && seen.contains("<split>") {
            rustix::io::write(&controller, b"\x1b[200~synthetic").unwrap();
            partial = true;
        }
        if !late && seen.contains("<late>") {
            // The previous query targeted column four. A late report
            // cannot prove the next query reached a clean decoder.
            rustix::io::write(&controller, b"\x1b[1;4R\x1b[200~partial").unwrap();
            late = true;
        }
        if seen.contains("<withhold>") {
            withheld |= seen.matches("\x1b[6n").count() > reports;
        } else if seen.matches("\x1b[6n").count() > reports {
            if partial && reports == 1 {
                rustix::io::write(&controller, b"-paste\x1b[201~").unwrap();
            }
            let mut report = format!("\x1b[1;{}R", reports + 1);
            if reports == 2 {
                // One write, with the paste opening immediately after the
                // requested reply. The rest arrives only after the check.
                report.push_str("\x1b[200~synthetic");
            }
            assert_eq!(
                rustix::io::write(&controller, report.as_bytes()).unwrap(),
                report.len()
            );
            reports += 1;
        }
        if !continued && seen.contains("<continue>") {
            rustix::io::write(&controller, b"-paste\x1b[201~\r").unwrap();
            continued = true;
        }
        if !resumed && seen.contains("<new-reader>") {
            rustix::io::write(&controller, b"\x1b[201~\x1b[19~").unwrap();
            resumed = true;
        }
        if Instant::now() >= deadline {
            if let Some(group) = process::Pid::from_raw(child.id() as i32) {
                let _ = process::kill_process_group(group, process::Signal::KILL);
            }
            let _ = child.kill();
            child.wait().unwrap();
            panic!(
                "PTY fixture timed out, output {:?}",
                String::from_utf8_lossy(&output)
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let output = String::from_utf8_lossy(&output);
    assert!(
        status.success()
            && sent
            && armed
            && at_helper
            && !output.contains("fixture-only")
            && partial
            && continued
            && reports == 3
            && late
            && withheld
            && resumed
            && output.contains("<restored>"),
        "{output}"
    );
    assert!(!output.contains("synthetic-paste"), "terminal echoed input");
}

#[tokio::test]
#[ignore = "subprocess of private_handoff_flushes_input_reaps_and_restores"]
async fn handoff_fixture() {
    if env::var_os(FIXTURE).is_none() {
        return;
    }
    process::setsid().unwrap();
    let input = io::stdin();
    assert!(target().await.is_err());
    process::ioctl_tiocsctty(&input).unwrap();
    let bound = target().await.unwrap();

    let home = env::current_dir().unwrap();
    let request = SessionId::new();
    let mut launch = GentSecretLaunch {
        binary: std::fs::metadata(std::env::current_exe().unwrap())
            .unwrap()
            .into(),
        executable: home.join("fake-helper"),
        home,
        request_id: request.to_string(),
        chat_id: SessionId::new().to_string(),
        registration_generation: 42,
        node_id: SessionId::new().to_string(),
        expires_at: request.0.get_timestamp().unwrap().to_unix().0 + 300,
    };
    let mut before = termios::tcgetattr(&input).unwrap();
    before
        .local_modes
        .insert(LocalModes::ECHO | LocalModes::ICANON);
    termios::tcsetattr(&input, OptionalActions::Now, &before).unwrap();
    let assert_restored = || {
        // On macOS switching back to canonical mode sets PENDIN until
        // the driver checks its input queue, even if the queue is empty.
        // Check for stray bytes first, then compare every mode bit.
        assert_eq!(ioctl_fionread(&input).unwrap(), 0);
        let after = termios::tcgetattr(&input).unwrap();
        assert_eq!(after.local_modes, before.local_modes);
        assert_eq!(after.input_modes, before.input_modes);
        assert_eq!(after.output_modes, before.output_modes);
        assert!(matches!(
            process::waitpid(None, WaitOptions::NOHANG),
            Err(Errno::CHILD)
        ));
    };
    // A missing helper must leave the verified manual fallback available.
    let mut spawned = false;
    assert_eq!(
        enter(&launch, &bound, &mut spawned)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert!(!spawned);
    assert_restored();
    // The daemon may take time to answer. Neither an entirely different
    // tty nor a replacement tmux client on the original tty may launch.
    fs::write(&launch.executable, "#!/bin/sh\necho launched > marker\n").unwrap();
    fs::set_permissions(&launch.executable, fs::Permissions::from_mode(0o700)).unwrap();
    // Even an otherwise eligible tty cannot run a replacement helper.
    assert!(enter(&launch, &bound, &mut spawned).await.is_err());
    assert!(!spawned);
    assert_restored();
    launch.binary = fs::metadata(&launch.executable).unwrap().into();
    assert!(
        enter(&launch, &Target::fixture("/dev/other"), &mut spawned)
            .await
            .is_err()
    );
    assert!(!spawned);
    for current in [Some(2), None] {
        assert!(
            enter_with_probe(
                &launch,
                &bound.tty,
                Some(&1),
                &mut spawned,
                async |_: &str| Ok(current)
            )
            .await
            .is_err()
        );
        assert!(!spawned);
        assert_restored();
    }
    assert!(!launch.home.join("marker").exists());
    for action in ["exit 0", "exit 3", "kill -KILL $$", "kill -STOP $$"] {
        fs::write(
            &launch.executable,
            format!(
                r#"#!/bin/sh
set -eu
test -z "${{QUIP_GENT_PTY_FIXTURE-}}"
test "$#" = 11
test "$1" = --home
test "$2" = "$PWD"
test "$3 $4 $5" = "secret enter {}"
test "$6 $7 $8 $9" = "--expect-chat {} --expect-generation 42"
test "${{10}} ${{11}}" = "--expect-node {}"
{}
{action}
"#,
                launch.request_id,
                launch.chat_id,
                launch.node_id,
                if action == "kill -STOP $$" {
                    "echo '<waiting>' >&2"
                } else {
                    ""
                }
            ),
        )
        .unwrap();
        fs::set_permissions(&launch.executable, fs::Permissions::from_mode(0o700)).unwrap();

        launch.binary = fs::metadata(&launch.executable).unwrap().into();
        let mut spawned = false;
        if action == "kill -STOP $$" {
            // Cancel during a paste, before the suspended helper reads a byte.
            tokio::select! {
                result = enter(&launch, &bound, &mut spawned) => panic!("helper exited early {result:?}"),
                () = async {
                    while ioctl_fionread(&input).unwrap() < PASTE.len() as u64 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                } => {}
            }
        } else {
            assert_eq!(
                enter(&launch, &bound, &mut spawned).await.is_ok(),
                action == "exit 0"
            );
        }
        assert!(spawned);
        assert_restored();

        if action == "kill -STOP $$" {
            // Keep the same foreground PTY throughout. A replacement
            // client or a failed probe must stop and reap a blocked helper.
            for replacement in [Ok(Some(2)), Ok(None), Err(unavailable())] {
                let mut probes = [Ok(Some(1)), Ok(Some(1)), replacement].into_iter();
                let start = tokio::time::Instant::now();
                let mut spawned = false;
                let result = enter_with_probe(
                    &launch,
                    &bound.tty,
                    Some(&1),
                    &mut spawned,
                    async |_: &str| probes.next().unwrap(),
                )
                .await;
                assert!(result.is_err());
                assert!(spawned);
                assert!(start.elapsed() >= 2 * CLIENT_RECHECK);
                assert!(probes.next().is_none());
                assert_restored();
            }
        }
    }
    // Exercise the same reader, display and terminal-mode transitions
    // as the interactive client, including a split paste racing the probe.
    use crate::terminal::events::Events;
    use crossterm::event::{Event, KeyCode};
    let mut guard = crate::terminal::TerminalGuard::enter(crate::TerminalMode::Fullscreen).unwrap();
    let mut events = Events::new().unwrap();
    eprintln!("<arm-reader>");
    assert!(matches!(events.next().await,Some(Ok(Event::Key(k))) if k.code == KeyCode::F(10)));
    // A scheduling check can see the key, lose the select and leave it
    // queued for the next iteration. Both read paths preserve order.
    let (mut events, key) = crate::app::read_after_cancelled_wait(events).await;
    assert!(matches!(key, Event::Key(k) if k.code == KeyCode::Char('k')));
    assert!(matches!(events.next().await, Some(Ok(Event::Key(k))) if k.code == KeyCode::Char('j')));
    eprintln!("<got-f10>");
    let mut winsize = termios::tcgetwinsize(&input).unwrap();
    winsize.ws_col = 95;
    tcsetwinsize(&input, winsize).unwrap();
    assert!(matches!(
        events.next().await,
        Some(Ok(Event::Resize(95, 40)))
    ));
    eprintln!("<got-resize>");
    // The network response may win select with an outstanding read.
    // Cancelling this future must leave no task touching the keyboard.
    assert!(
        tokio::time::timeout(Duration::from_millis(20), events.next())
            .await
            .is_err()
    );
    drop(events);
    let flags = fcntl_getfl(&input).unwrap();
    assert!(reader_idle());
    assert_eq!(fcntl_getfl(&input).unwrap(), flags);
    fs::write(
        &launch.executable,
        r#"#!/bin/sh
echo '<enter-in-helper>' >&2
IFS= read -r text
test "$text" = fixture-only
"#,
    )
    .unwrap();
    launch.binary = fs::metadata(&launch.executable).unwrap().into();
    let mut spawned = false;
    guard
        .private_entry(async { enter(&launch, &bound, &mut spawned).await.unwrap() })
        .await
        .unwrap();
    assert!(spawned);
    eprintln!("<split>");
    while ioctl_fionread(&input).unwrap() == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut events = Events::new().unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), events.next())
            .await
            .is_err()
    );
    drop(events);
    assert!(!reader_idle());
    assert_eq!(fcntl_getfl(&input).unwrap(), flags);
    let mut events = Events::new().unwrap();
    assert!(matches!(events.next().await, Some(Ok(Event::Paste(_)))));
    drop(events);
    let mode = termios::tcgetattr(&input).unwrap();
    assert!(
        !reader_idle(),
        "a reply followed by an incomplete paste is busy"
    );
    assert_eq!(fcntl_getfl(&input).unwrap(), flags);
    let after = termios::tcgetattr(&input).unwrap();
    assert_eq!(after.local_modes, mode.local_modes);
    use termios::SpecialCodeIndex as Code;
    for code in [
        Code::VEOL,
        Code::VEOF,
        Code::VERASE,
        Code::VKILL,
        Code::VEOL2,
    ] {
        assert_eq!(after.special_codes[code], mode.special_codes[code]);
    }
    eprintln!("<continue>");
    let mut events = Events::new().unwrap();
    assert!(matches!(events.next().await, Some(Ok(Event::Paste(_)))));
    assert!(matches!(events.next().await, Some(Ok(Event::Key(k))) if k.code == KeyCode::Enter));
    drop(events);
    // A previously responsive terminal can stop answering cursor probes.
    // Report that the reader isn't verified, restore the original flags,
    // and still let the application read an explicit recovery key.
    eprintln!("<withhold>");
    let start = Instant::now();
    assert!(!reader_idle());
    assert_eq!(fcntl_getfl(&input).unwrap(), flags);
    eprintln!("<late>");
    while ioctl_fionread(&input).unwrap() == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!reader_idle());
    let mut events = Events::new().unwrap();
    eprintln!("<new-reader>");
    assert!(matches!(events.next().await, Some(Ok(Event::Paste(_)))));
    assert!(matches!(events.next().await, Some(Ok(Event::Key(k))) if k.code == KeyCode::F(8)));
    assert!(start.elapsed() < Duration::from_secs(6));
    drop(events);
    drop(guard);
    assert_restored();
    eprintln!("<restored>");
}

// A hung-up PTY can report readable EOF forever. Use a separate process
// so a decoder regression cannot hang the test runner's terminal.
#[test]
#[cfg(target_os = "linux")]
fn closing_the_terminal_mid_paste_ends_the_read() {
    const CLOSED: &str = "QUIP_TEST_TTY_HANGUP";
    if env::var_os(CLOSED).is_some() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            use crate::terminal::events::Events;
            crossterm::terminal::enable_raw_mode().unwrap();
            let mut events = Events::new().unwrap();
            fs::write("ready", []).unwrap();
            while ioctl_fionread(io::stdin()).unwrap() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(30), events.next())
                    .await
                    .is_err()
            );
            assert_eq!(ioctl_fionread(io::stdin()).unwrap(), 0);
            // Close the controller after the tty check and before the decoder reads.
            use nix::poll::{PollFd, PollFlags, poll};
            let result = crate::terminal::events::nonblocking(|| {
                let input = io::stdin();
                let mut fds = [PollFd::new(input.as_fd(), PollFlags::POLLIN)];
                fs::write("consumed", []).unwrap();
                assert_eq!(poll(&mut fds, 2000u16).unwrap(), 1);
                assert!(fds[0].revents().unwrap().contains(PollFlags::POLLHUP));
                fs::write("hung-up", []).unwrap();
                crate::terminal::events::poll_input()
            });
            assert!(!matches!(result, Ok(true)));
            assert!(matches!(events.next().await, Some(Err(_)) | None));
            fs::write("closed", []).unwrap();
        });
        return;
    }
    // A concurrent test may spawn between openpt and a separate fcntl.
    let controller =
        openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC).unwrap();
    grantpt(&controller).unwrap();
    unlockpt(&controller).unwrap();
    let tty = open(
        ptsname(&controller, Vec::new()).unwrap().as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    let home = tempfile::tempdir().unwrap();
    let module = module_path!().split_once("::").unwrap().1;
    let mut child = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::closing_the_terminal_mid_paste_ends_the_read"),
        ])
        .env_clear()
        .env(CLOSED, "1")
        .current_dir(home.path())
        .stdin(tty)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut controller = Some(controller);
    let mut sent = false;
    while child.try_wait().unwrap().is_none() {
        if !sent && home.path().join("ready").exists() {
            let partial = b"\x1b[200~partial";
            assert_eq!(
                rustix::io::write(controller.as_ref().unwrap(), partial).unwrap(),
                partial.len()
            );
            sent = true;
        }
        if home.path().join("consumed").exists() {
            drop(controller.take());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            child.wait().unwrap();
            panic!(
                "Reader did not finish after PTY loss. Sent {sent}, consumed {}, hangup {}, closed {}",
                home.path().join("consumed").exists(),
                home.path().join("hung-up").exists(),
                home.path().join("closed").exists()
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(child.wait().unwrap().success());
    assert!(sent && home.path().join("closed").exists());
}
