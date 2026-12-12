use quip_test_support::{
    fixture_bin::{FIXTURE_TARGET, fixture_bin, override_variable},
    process::{
        ChildGuard, PidHolder, assert_gone as assert_gone_by_file, reexec, sigkill, sigkill_group,
        test_name,
    },
};
use rustix::{
    fs::{Mode, OFlags, open},
    io::Errno,
    io::{FdFlags, fcntl_setfd},
    process::{Pid, WaitId, WaitIdOptions, getpgid, getsid, test_kill_process, waitid},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{Winsize, tcsetwinsize},
};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::OwnedFd,
        unix::{
            fs::PermissionsExt,
            process::{CommandExt, ExitStatusExt},
        },
    },
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

fn pid(raw: u32) -> Pid {
    Pid::from_raw(raw as i32).unwrap()
}

/// Waits until no process has this PID.
fn assert_gone(raw: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while test_kill_process(pid(raw)).is_ok() {
        assert!(
            Instant::now() < deadline,
            "process {raw} survived its guard"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_spawned_guard_kills_its_whole_group_on_drop() {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "sleep 600 & echo $!; wait"])
        .stdout(Stdio::piped());
    let mut guard = ChildGuard::spawn(&mut command).unwrap();
    let leader = guard.id();
    assert_eq!(getpgid(Some(pid(leader))).unwrap(), pid(leader));
    let mut line = String::new();
    BufReader::new(guard.stdout().unwrap())
        .read_line(&mut line)
        .unwrap();
    let sleeper: u32 = line.trim().parse().unwrap();
    assert!(test_kill_process(pid(sleeper)).is_ok());
    drop(guard);
    assert_gone(leader);
    assert_gone(sleeper);
}

#[test]
fn a_leader_guard_kills_the_group_of_a_leader_that_exited_first() {
    // process_group(0) stands in for a child that makes itself a group
    // leader, as quip-pty-exec does with setsid.
    let child = Command::new("/bin/sh")
        .args(["-c", "sleep 600 >/dev/null 2>&1 & echo $!"])
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut guard = ChildGuard::leader(child);
    let leader = guard.id();
    let mut line = String::new();
    BufReader::new(guard.stdout().unwrap())
        .read_line(&mut line)
        .unwrap();
    let sleeper: u32 = line.trim().parse().unwrap();
    // Wait for the leader to exit without reaping it. The zombie still holds
    // its PID, and its group still holds the sleeper.
    loop {
        match waitid(
            WaitId::Pid(pid(leader)),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        ) {
            Ok(_) => break,
            Err(Errno::INTR) => {}
            Err(error) => panic!("cannot wait for the leader: {error}"),
        }
    }
    assert!(test_kill_process(pid(sleeper)).is_ok());
    drop(guard);
    assert_gone(leader);
    assert_gone(sleeper);
}

#[test]
fn an_adopted_child_is_killed_alone_and_a_reaped_child_is_left_alone() {
    let child = Command::new("/bin/sleep").arg("600").spawn().unwrap();
    let raw = child.id();
    // The child shares this test's process group, which must survive.
    assert_eq!(getpgid(Some(pid(raw))).unwrap(), getpgid(None).unwrap());
    drop(ChildGuard::new(child));
    assert_gone(raw);

    let mut guard = ChildGuard::spawn(Command::new("/bin/sh").args(["-c", "exit 3"])).unwrap();
    assert_eq!(guard.wait_within(Duration::from_secs(5)).code(), Some(3));
    assert_eq!(guard.try_wait().unwrap().unwrap().code(), Some(3));
    // Killing a reaped child must not signal its possibly reused PID.
    guard.kill();

    let output = ChildGuard::spawn(
        Command::new("/bin/sh")
            .args(["-c", "printf out; printf err >&2"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .unwrap()
    .wait_with_output()
    .unwrap();
    assert_eq!(
        (&output.stdout[..], &output.stderr[..]),
        (&b"out"[..], &b"err"[..])
    );
}

#[test]
fn fixture_bin_builds_the_pty_trampoline_once() {
    assert_eq!(
        override_variable("quip-pty-exec"),
        "QUIP_TEST_BIN_QUIP_PTY_EXEC"
    );
    let path = fixture_bin("quip-test-support", "quip-pty-exec");
    if std::env::var_os(override_variable("quip-pty-exec")).is_none() {
        assert!(
            path.ends_with(format!("{FIXTURE_TARGET}/debug/quip-pty-exec")),
            "{path:?}"
        );
    }
    let metadata = std::fs::metadata(&path).unwrap();
    assert!(metadata.is_file());
    assert_ne!(metadata.permissions().mode() & 0o111, 0);
    assert_eq!(fixture_bin("quip-test-support", "quip-pty-exec"), path);
}

#[test]
fn pty_exec_refuses_without_a_terminal_and_explains_its_usage() {
    let exec = env!("CARGO_BIN_EXE_quip-pty-exec");
    let output = Command::new(exec)
        .args(["/bin/sh", "-c", "echo ran"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "the program must not run");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("standard input cannot become the controlling terminal"),
        "{output:?}"
    );

    let output = Command::new(exec).stdin(Stdio::null()).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(output.stderr, b"usage: quip-pty-exec PROGRAM [ARGS...]\n");
}

// Standard input and `/dev/tty` are each recognised by the terminal's size,
// which `stty` reads from the descriptor itself. `tty` names standard input
// by searching `/dev` for its device, as macOS's `ttyname` does, while the
// other terminal tests of a full run create and remove entries there; it
// printed `not a tty` once in such a run.
const SCRIPT: &str = "printf 'pid=%s\\n' \"$$\"; \
    printf 'stdin=%s\\n' \"$(stty size)\"; \
    printf 'size=%s\\n' \"$(stty size < /dev/tty)\"; \
    printf 'ready\\n'; \
    read reply; \
    printf 'got=%s\\n' \"$reply\"";

#[test]
fn pty_exec_gives_the_program_the_pseudo_terminal_as_controlling_terminal() {
    let exec = fixture_bin("quip-test-support", "quip-pty-exec");
    let primary = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    // openpt takes CLOEXEC only on Linux; the program must not hold the
    // primary side.
    fcntl_setfd(&primary, FdFlags::CLOEXEC).unwrap();
    grantpt(&primary).unwrap();
    unlockpt(&primary).unwrap();
    let name = ptsname(&primary, Vec::new()).unwrap();
    let secondary = open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    // An unusual size that no developer terminal is likely to share.
    tcsetwinsize(
        &secondary,
        Winsize {
            ws_row: 37,
            ws_col: 101,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();
    let stdio = |fd: &OwnedFd| Stdio::from(fd.try_clone().unwrap());
    let child = Command::new(&exec)
        .args(["/bin/sh", "-c", SCRIPT])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(stdio(&secondary))
        .stdout(stdio(&secondary))
        .stderr(stdio(&secondary))
        .spawn()
        .unwrap();
    drop(secondary);
    let mut guard = ChildGuard::leader(child);
    let leader = pid(guard.id());

    let mut writer = File::from(primary.try_clone().unwrap());
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = File::from(primary);
        let mut buffer = [0; 4096];
        // The read ends with EOF or EIO once every secondary descriptor closes.
        while let Ok(read @ 1..) = reader.read(&mut buffer) {
            if sender.send(buffer[..read].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut screen = Vec::new();
    let read_until = |marker: &str, screen: &mut Vec<u8>| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !String::from_utf8_lossy(screen).contains(marker) {
            let left = deadline.saturating_duration_since(Instant::now());
            match receiver.recv_timeout(left) {
                Ok(bytes) => screen.extend(bytes),
                Err(_) => panic!(
                    "no {marker:?} from the terminal: {:?}",
                    String::from_utf8_lossy(screen)
                ),
            }
        }
    };
    read_until("ready", &mut screen);
    // While the program waits for input, it leads its own session and group.
    assert_eq!(getsid(Some(leader)).unwrap(), leader);
    assert_eq!(getpgid(Some(leader)).unwrap(), leader);
    writer.write_all(b"go\n").unwrap();
    read_until("got=go", &mut screen);
    assert!(guard.wait_within(Duration::from_secs(10)).success());

    let text = String::from_utf8_lossy(&screen).replace('\r', "");
    let value = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("no {key} in {text:?}"))
            .to_owned()
    };
    // exec, not fork: the program runs in the trampoline's process.
    assert_eq!(value("pid"), leader.as_raw_pid().to_string());
    // Standard input is this terminal, and so is the controlling terminal.
    assert_eq!(value("stdin"), "37 101");
    assert_eq!(value("size"), "37 101");
}

quip_test_support::helper!(exit_with_the_requested_code, {
    let code = std::env::var("QUIP_TEST_EXIT_CODE").unwrap();
    std::process::exit(code.parse().unwrap());
});

#[test]
fn helpers_run_only_in_a_process_started_for_them() {
    // A direct call, like an --include-ignored run, skips the body, which
    // would panic here without its variable.
    exit_with_the_requested_code();
    assert_eq!(
        test_name("self_check::process", "helper"),
        "process::helper"
    );
    assert_eq!(test_name("blobs", "helper"), "helper");
    let status = quip_test_support::reexec!(exit_with_the_requested_code)
        .env("QUIP_TEST_EXIT_CODE", "73")
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    // A name that matches no test runs nothing and still succeeds, which is
    // why callers check an effect of the helper rather than success.
    let output = reexec("exit_with_the_requested_code")
        .env("QUIP_TEST_EXIT_CODE", "73")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("running 0 tests"),
        "{output:?}"
    );
}

#[test]
fn a_pid_holder_records_its_pid_until_it_is_killed() {
    let root = tempfile::Builder::new()
        .prefix("quip-pid-")
        .tempdir_in("/tmp")
        .unwrap();
    let mut holder = PidHolder::spawn(root.path().join("holder.pid"));
    let raw = holder.pid();
    assert_eq!(
        fs::read_to_string(holder.pid_file()).unwrap().trim(),
        raw.to_string()
    );
    assert!(holder.alive());
    assert!(test_kill_process(pid(raw)).is_ok());
    sigkill(raw);
    assert_eq!(holder.wait().signal(), Some(9));
    assert!(!holder.alive());
    assert_gone_by_file(holder.pid_file(), Duration::from_secs(5));

    let second = PidHolder::spawn(root.path().join("second.pid"));
    let file = second.pid_file().to_owned();
    drop(second);
    assert_gone_by_file(&file, Duration::from_secs(5));
}

#[test]
fn sigkill_group_kills_every_member() {
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "sleep 600 & echo $!; wait"])
        .stdout(Stdio::piped());
    let mut guard = ChildGuard::spawn(&mut command).unwrap();
    let leader = guard.id();
    let mut line = String::new();
    BufReader::new(guard.stdout().unwrap())
        .read_line(&mut line)
        .unwrap();
    let sleeper: u32 = line.trim().parse().unwrap();
    sigkill_group(leader);
    assert_eq!(guard.wait_within(Duration::from_secs(5)).signal(), Some(9));
    assert_gone(sleeper);
}

#[test]
#[should_panic(expected = "refusing to kill the test process")]
fn sigkill_refuses_the_test_process() {
    sigkill(std::process::id());
}

#[test]
#[should_panic(expected = "refusing to signal process 1")]
fn sigkill_refuses_init() {
    sigkill(1);
}

#[test]
#[should_panic(expected = "refusing to kill the test's own process group")]
fn sigkill_group_refuses_the_tests_own_group() {
    let own = getpgid(None).unwrap().as_raw_pid();
    sigkill_group(u32::try_from(own).unwrap());
}

#[test]
#[should_panic(expected = "is still running")]
fn assert_gone_fails_for_a_running_process() {
    let root = tempfile::Builder::new()
        .prefix("quip-pid-")
        .tempdir_in("/tmp")
        .unwrap();
    let holder = PidHolder::spawn(root.path().join("holder.pid"));
    assert_gone_by_file(holder.pid_file(), Duration::from_millis(50));
}
