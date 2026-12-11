//! The PTY trampoline: starts a new session, makes standard input its
//! controlling terminal, and replaces itself with a program.
//!
//! The PTY harness starts it with a pseudo-terminal's secondary side as
//! standard input, output and error. Without a controlling terminal of its
//! own, a terminal program queries `/dev/tty` for its size and keyboard
//! support, and `/dev/tty` is the test runner's terminal when it has one.
//!
//! The `quip-pty-exec` binary runs it, and so can any other binary that must
//! work on its own, such as `quip-perf __pty-exec`, which a CI job runs
//! without this package's binaries.

use std::{
    ffi::OsString,
    io,
    os::unix::process::CommandExt,
    process::{Command, ExitCode},
};

/// Runs the trampoline for `name` (as it appears in messages) with the
/// arguments after the command: `PROGRAM [ARGS...]`. Returns only on
/// failure: 2 for a usage error, 1 when the terminal cannot be set up and
/// 127 when the program cannot run.
pub fn run(name: &str, args: impl IntoIterator<Item = OsString>) -> ExitCode {
    let mut args = args.into_iter();
    let Some(program) = args.next() else {
        eprintln!("usage: {name} PROGRAM [ARGS...]");
        return ExitCode::from(2);
    };
    if let Err(error) = rustix::process::setsid() {
        eprintln!("{name}: cannot start a new session: {error}");
        return ExitCode::from(1);
    }
    if let Err(error) = rustix::process::ioctl_tiocsctty(io::stdin()) {
        eprintln!("{name}: standard input cannot become the controlling terminal: {error}");
        return ExitCode::from(1);
    }
    let error = Command::new(&program).args(args).exec();
    eprintln!("{name}: cannot run {}: {error}", program.to_string_lossy());
    ExitCode::from(127)
}
