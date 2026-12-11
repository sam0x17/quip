use quip_test_support::{
    fixture_bin::fixture_bin,
    pty::{Predicate, Replies, Size, Spawn, Terminal},
};
use rustix::{
    process::{Pid, getsid},
    termios::LocalModes,
};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(10);

fn shell(script: &str) -> Spawn {
    Spawn::new(fixture_bin("quip-test-support", "quip-pty-exec"), "/bin/sh")
        .args(["-c", script])
        .env("PATH", "/usr/bin:/bin")
}

#[test]
fn a_program_leads_its_session_on_a_terminal_of_the_requested_size() {
    // /dev/tty opens only for a process with a controlling terminal, and
    // must be this one, not the test runner's.
    let mut terminal = Terminal::spawn(
        shell("printf 'size=%s\\n' \"$(stty size </dev/tty)\"; read reply; echo \"got=$reply\"")
            .size(Size::new(120, 40)),
    )
    .unwrap();
    let shown = terminal
        .wait_for(Predicate::row("size=40 120"), WAIT)
        .unwrap();
    assert!(shown >= terminal.spawned_at());
    let pid = Pid::from_raw(terminal.pid() as i32).unwrap();
    assert_eq!(getsid(Some(pid)).unwrap(), pid);
    let written = terminal.write(b"go\r").unwrap();
    let echoed = terminal.wait_for(Predicate::row("got=go"), WAIT).unwrap();
    assert!(echoed >= written, "{echoed:?} before {written:?}");
    let finish = terminal.finish(WAIT).unwrap();
    assert!(finish.status.unwrap().success());
    assert!(finish.terminal_restored(), "{finish:?}");
    assert!(finish.screen.contains("got=go"));
    let activity = terminal.activity();
    assert!(activity.chunks >= 2 && activity.bytes > 0, "{activity:?}");
    assert!(activity.first_chunk <= activity.last_chunk);
}

#[test]
fn queries_are_answered_and_a_terminal_left_raw_is_reported() {
    // The program reads the cursor position report and shows its bytes,
    // and leaves line editing and echo off.
    let script = "stty -icanon -echo min 6 time 20; printf '\\033[3;5H\\033[6n'; \
                  head -c 6 | od -An -c | tr -s ' '; echo done";
    let mut terminal = Terminal::spawn(shell(script).replies(Replies::Dark)).unwrap();
    terminal
        .wait_for(Predicate::contains("033 [ 3 ; 5 R"), WAIT)
        .unwrap();
    terminal.wait_for(Predicate::row("done"), WAIT).unwrap();
    let finish = terminal.finish(WAIT).unwrap();
    assert!(finish.status.unwrap().success());
    let after = finish
        .modes_after
        .expect("the modes are read after the program exits");
    assert!(!after.contains(LocalModes::ICANON) && !after.contains(LocalModes::ECHO));
    assert!(!finish.terminal_restored(), "{finish:?}");
    assert_eq!(terminal.activity().replies, 1);
}

#[test]
fn frame_ends_quiet_and_timeouts_are_reported() {
    let mut terminal = Terminal::spawn(shell(
        "printf '\\033[?2026hone\\033[?2026l'; sleep 0.3; \
         printf '\\033[?2026htwo\\033[?2026l'; sleep 30",
    ))
    .unwrap();
    terminal.wait_for(Predicate::contains("two"), WAIT).unwrap();
    let started = Instant::now();
    let last = terminal.quiet(Duration::from_millis(200), WAIT).unwrap();
    assert!(Instant::now() - last >= Duration::from_millis(200));
    assert!(started.elapsed() < WAIT);
    assert_eq!(terminal.activity().frame_ends, 2);
    let timeout = terminal
        .wait_for(Predicate::contains("three"), Duration::from_millis(100))
        .unwrap_err();
    assert_eq!(timeout.predicate, "contains \"three\"");
    assert!(!timeout.closed);
    assert!(timeout.screen.contains("onetwo"), "{timeout:?}");
    // The program is killed with its group when it outlives the wait.
    let finish = terminal.finish(Duration::from_millis(50)).unwrap();
    assert_eq!(finish.status, None);
}

#[test]
fn a_program_that_exits_early_ends_a_wait_with_its_status() {
    let mut terminal = Terminal::spawn(shell("echo bye; exit 7")).unwrap();
    let timeout = terminal
        .wait_for(Predicate::contains("never shown"), WAIT)
        .unwrap_err();
    assert!(timeout.waited < Duration::from_secs(5), "{timeout:?}");
    assert_eq!(
        timeout.exit.and_then(|status| status.code()),
        Some(7),
        "{timeout:?}"
    );
    assert!(
        timeout
            .to_string()
            .ends_with("(the program ended with exit status: 7)"),
        "{timeout}"
    );
    assert!(timeout.screen.contains("bye"), "{timeout:?}");
    let finish = terminal.finish(WAIT).unwrap();
    assert_eq!(finish.status.and_then(|status| status.code()), Some(7));
    let exited = finish.exited_at.expect("the exit was seen");
    assert!(exited >= terminal.spawned_at());
    assert!(finish.terminal_restored(), "{finish:?}");
}

#[test]
fn a_descendant_holding_the_terminal_does_not_hold_a_wait() {
    // The background job ignores the hangup and keeps the terminal open
    // after the program exits.
    let mut terminal = Terminal::spawn(shell("trap '' HUP; sleep 8 & exit 3")).unwrap();
    let timeout = terminal
        .wait_for(Predicate::contains("never shown"), WAIT)
        .unwrap_err();
    assert!(timeout.waited < Duration::from_secs(6), "{timeout:?}");
    assert_eq!(
        timeout.exit.and_then(|status| status.code()),
        Some(3),
        "{timeout:?}"
    );
    let finish = terminal.finish(WAIT).unwrap();
    assert_eq!(finish.status.and_then(|status| status.code()), Some(3));
}
