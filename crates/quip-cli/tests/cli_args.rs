//! A chat command line's own diagnostics, end to end: what the CLI prints
//! on stderr and how it exits for flags it refuses, before any daemon is
//! asked. A listener stands at the daemon socket of each test's state
//! directory, so a connection would show.

use std::{
    os::unix::{fs::PermissionsExt, net::UnixListener},
    process::{Command, Output, Stdio},
};

struct Fixture {
    directory: tempfile::TempDir,
    listener: UnixListener,
}

impl Fixture {
    fn new() -> Self {
        // A short root keeps the socket path within macOS's limit.
        let directory = tempfile::Builder::new()
            .prefix("quip-args-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let listener = UnixListener::bind(directory.path().join("daemon.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        Self {
            directory,
            listener,
        }
    }

    /// Runs the CLI with `arguments` after its state and config
    /// directories.
    fn run(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_quip"))
            .env_remove("HOME")
            .env_remove("NO_COLOR")
            .current_dir(self.directory.path())
            .stdin(Stdio::null())
            .arg("--state-dir")
            .arg(self.directory.path())
            .arg("--config-dir")
            .arg(self.directory.path().join("config"))
            .args(arguments)
            .output()
            .unwrap()
    }

    /// Runs the CLI with `arguments` and checks that it printed `stderr`
    /// alone and exited 1 without asking the daemon.
    fn refused(&self, arguments: &[&str], stderr: &str) {
        let output = self.run(arguments);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{arguments:?}: {output:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            stderr,
            "{arguments:?}"
        );
        assert_eq!(
            self.listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "{arguments:?}"
        );
    }
}

/// Each flag of the reference CLI that Quip does not implement says so and
/// exits 1, in print mode, before the terminal would start, and after
/// `resume` or `continue`.
#[test]
fn a_flag_quip_does_not_implement_says_so_and_exits_1() {
    let fixture = Fixture::new();
    for (arguments, stderr) in [
        (
            &["--offline", "hello"][..],
            "Error: --offline is not supported yet\n",
        ),
        (
            &["-p", "--skill", "./review", "hello"],
            "Error: --skill is not supported yet\n",
        ),
        (
            &["-e", "./ext.ts", "-ne"],
            "Error: --extension is not supported yet\nError: --no-extensions is not supported yet\n",
        ),
        (
            &["resume", "--session-dir", "/tmp/sessions"],
            "Error: --session-dir is not supported; use --state-dir\n",
        ),
        (
            &["continue", "--api-key", "sk-test"],
            "Error: --api-key is not supported; configure the endpoint's auth in settings\n",
        ),
        // `-na` is a flag of its own, not `-n a`.
        (
            &["--print", "-na", "hello"],
            "Error: --no-approve is not supported yet\n",
        ),
        (
            &["-nc", "-np", "-ns"],
            "Error: --no-context-files is not supported yet\n\
             Error: --no-prompt-templates is not supported yet\n\
             Error: --no-skills is not supported yet\n",
        ),
        // Refused before the help is printed.
        (
            &["--system-prompt", "Be brief.", "--help"],
            "Error: --system-prompt is not supported yet\n",
        ),
    ] {
        fixture.refused(arguments, stderr);
    }
}

/// An empty name, or one the journal cannot store, stops before the daemon
/// is asked, wherever the flag stands.
#[test]
fn a_name_that_cannot_be_used_exits_1() {
    let fixture = Fixture::new();
    let long = "x".repeat(1025);
    for (arguments, stderr) in [
        (
            &["--name", "  ", "hello"][..],
            "Error: --name requires a non-empty value\n",
        ),
        (
            &["-p", "-n", "", "hello"],
            "Error: --name requires a non-empty value\n",
        ),
        (
            &["continue", "--name", "a\nb"],
            "Error: --name must be one line of at most 1024 bytes\n",
        ),
        (
            &["resume", "-n", &long],
            "Error: --name must be one line of at most 1024 bytes\n",
        ),
        (
            &["-n", "", "--help"],
            "Error: --name requires a non-empty value\n",
        ),
    ] {
        fixture.refused(arguments, stderr);
    }
}
