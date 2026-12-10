//! `quip-pty-exec PROGRAM [ARGS...]` starts a new session, makes standard
//! input its controlling terminal, and replaces itself with `PROGRAM`.
//!
//! The PTY harness starts it with a pseudo-terminal's secondary side as
//! standard input, output and error. Without a controlling terminal of its
//! own, a terminal program queries `/dev/tty` for its size and keyboard
//! support, and `/dev/tty` is the test runner's terminal when it has one.
//! The work is [`quip_test_support::pty_exec::run`].

use std::{env, process::ExitCode};

fn main() -> ExitCode {
    quip_test_support::pty_exec::run("quip-pty-exec", env::args_os().skip(1))
}
