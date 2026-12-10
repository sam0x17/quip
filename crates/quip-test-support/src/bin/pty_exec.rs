//! `quip-pty-exec PROGRAM [ARGS...]` starts a new session, makes standard
//! input its controlling terminal, and replaces itself with `PROGRAM`.
//!
//! The PTY harness starts it with a pseudo-terminal's secondary side as
//! standard input, output and error. Without a controlling terminal of its
//! own, a terminal program queries `/dev/tty` for its size and keyboard
//! support, and `/dev/tty` is the test runner's terminal when it has one.

use std::{
    env, io,
    os::unix::process::CommandExt,
    process::{Command, ExitCode},
};

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let Some(program) = args.next() else {
        eprintln!("usage: quip-pty-exec PROGRAM [ARGS...]");
        return ExitCode::from(2);
    };
    if let Err(error) = rustix::process::setsid() {
        eprintln!("quip-pty-exec: cannot start a new session: {error}");
        return ExitCode::from(1);
    }
    if let Err(error) = rustix::process::ioctl_tiocsctty(io::stdin()) {
        eprintln!("quip-pty-exec: standard input cannot become the controlling terminal: {error}");
        return ExitCode::from(1);
    }
    let error = Command::new(&program).args(args).exec();
    eprintln!(
        "quip-pty-exec: cannot run {}: {error}",
        program.to_string_lossy()
    );
    ExitCode::from(127)
}
