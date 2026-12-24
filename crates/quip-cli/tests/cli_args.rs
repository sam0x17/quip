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

#[test]
fn connect_protocol_check_runs_without_a_profile_or_daemon() {
    let result = Command::new(env!("CARGO_BIN_EXE_quip"))
        .env_clear()
        .stdin(Stdio::null())
        .args(["--version", "--connect-protocol-v1"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(result.stderr.is_empty());
    assert_eq!(
        result.stdout,
        format!("{}\n", quip_types::PROTOCOL_VERSION).as_bytes()
    );
}

/// Each flag of the reference CLI that Quip does not implement says so and
/// exits 1, in print mode, before the terminal would start, and after
/// `resume` or `continue`.
#[test]
fn a_flag_quip_does_not_implement_says_so_and_exits_1() {
    let fixture = Fixture::new();
    for (arguments, stderr) in [
        (
            &["-p", "--session-dir", "./review", "hello"][..],
            "Error: --session-dir is not supported; use --state-dir\n",
        ),
        (
            &["--agent-dir", "private"],
            "Error: --agent-dir is not supported; use --config-dir\n",
        ),
        (
            &["continue", "--agent-dir=private"],
            "Error: --agent-dir is not supported; use --config-dir\n",
        ),
        (
            &["resume", "--session-dir", "/tmp/sessions"],
            "Error: --session-dir is not supported; use --state-dir\n",
        ),
        (
            &["continue", "--api-key", "sk-test"],
            "Error: --api-key is not supported; configure the endpoint's auth in settings\n",
        ),
        // Refused before the help is printed.
        (
            &["--api-key", "secret", "--help"],
            "Error: --api-key is not supported; configure the endpoint's auth in settings\n",
        ),
    ] {
        fixture.refused(arguments, stderr);
    }
}

#[test]
fn explicit_resources_are_checked_before_opening_a_chat() {
    let fixture = Fixture::new();
    for flag in ["--skill", "--prompt-template", "-e", "--extension"] {
        fixture.refused(
            &[
                "-p",
                "-ns",
                "-np",
                "-ne",
                "-nc",
                flag,
                "private-missing",
                "hello",
            ],
            "Error: could not inspect explicit resource path\n",
        );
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

/// An option a chat command line does not define, or one without its
/// value, is reported as the reference CLI reports it, after the chat flags'
/// own diagnostics, and exits 1, before the help or the version too.
#[test]
fn an_unknown_option_or_a_missing_value_exits_1_in_the_reference_words() {
    let fixture = Fixture::new();
    let thinking = "Warning: Invalid thinking level \"bogus\". Valid values: off, minimal, low, medium, high, xhigh, max\n";
    for (arguments, stderr) in [
        (&["--foo"][..], "Error: Unknown option: --foo\n".to_owned()),
        // The next argument is not taken for the option's value.
        (
            &["--foo=1", "--foo", "bar", "hello"],
            "Error: Unknown option: --foo\n".to_owned(),
        ),
        (
            &["-p", "--foo", "--bar", "hi"],
            "Error: Unknown options: --foo, --bar\n".to_owned(),
        ),
        (
            &["hello", "-x", "-y"],
            "Error: Unknown option: -x\nError: Unknown option: -y\n".to_owned(),
        ),
        (&["-pz", "hi"], "Error: Unknown option: -z\n".to_owned()),
        (&["-5"], "Error: Unknown option: -5\n".to_owned()),
        // An option at the end without its value.
        (&["--model"], "Error: Unknown option: --model\n".to_owned()),
        (
            &["--session"],
            "Error: Unknown option: --session\n".to_owned(),
        ),
        (&["--fork"], "Error: Unknown option: --fork\n".to_owned()),
        (
            &["-p", "hi", "-t"],
            "Error: Unknown option: -t\n".to_owned(),
        ),
        // A short one as typed, on its own line, also a flag Quip does not
        // implement and a multi-character short flag.
        (&["-e"], "Error: Unknown option: -e\n".to_owned()),
        (&["-xt"], "Error: Unknown option: -xt\n".to_owned()),
        (&["-pt"], "Error: Unknown option: -pt\n".to_owned()),
        (&["-pn"], "Error: Unknown option: -pn\n".to_owned()),
        (
            &["--exclude-tools"],
            "Error: Unknown option: --exclude-tools\n".to_owned(),
        ),
        (&["--name"], "Error: --name requires a value\n".to_owned()),
        (&["hi", "-n"], "Error: --name requires a value\n".to_owned()),
        (
            &["--tui-mode"],
            "Error: --tui-mode requires regular or fullscreen\n".to_owned(),
        ),
        (
            &["--tui-mode", "wide"],
            "Error: Invalid TUI mode \"wide\". Valid values: regular, fullscreen\n".to_owned(),
        ),
        // After `resume` and `continue`.
        (
            &["resume", "--foo", "abc"],
            "Error: Unknown option: --foo\n".to_owned(),
        ),
        (
            &["continue", "--session", "abc"],
            "Error: Unknown option: --session\n".to_owned(),
        ),
        (
            &["resume", "--foo", "abc", "--bar", "def"],
            "Error: Unknown options: --foo, --bar\n".to_owned(),
        ),
        (
            &["resume", "--foo"],
            "Error: Unknown option: --foo\n".to_owned(),
        ),
        (
            &["continue", "-x"],
            "Error: Unknown option: -x\n".to_owned(),
        ),
        (
            &["resume", "--model"],
            "Error: Unknown option: --model\n".to_owned(),
        ),
        // The flags' own diagnostics come first. A long option is reported
        // only when nothing before it is an error.
        (
            &["--thinking", "bogus", "--foo"],
            format!("{thinking}Error: Unknown option: --foo\n"),
        ),
        (
            &["-t", "read,+grep", "--foo"],
            "Error: -t: tool names cannot be mixed with +name or -name entries\n".to_owned(),
        ),
        (
            &["-t", "read,+grep", "-xt"],
            "Error: -t: tool names cannot be mixed with +name or -name entries\n\
             Error: Unknown option: -xt\n"
                .to_owned(),
        ),
        (&["-x", "--foo"], "Error: Unknown option: -x\n".to_owned()),
        (
            &["--offline", "-x"],
            "Error: Unknown option: -x\n".to_owned(),
        ),
        // Before the help and the version.
        (
            &["--help", "--foo"],
            "Error: Unknown option: --foo\n".to_owned(),
        ),
        (&["-x", "-h"], "Error: Unknown option: -x\n".to_owned()),
        (
            &["--version", "-n"],
            "Error: --name requires a value\n".to_owned(),
        ),
    ] {
        fixture.refused(arguments, &stderr);
    }
}

/// `-n` with its value attached begins like a multi-character short flag,
/// so it is refused as typed instead of naming the chat: a mistyped `-nt`
/// must not leave the chat's tools on.
#[test]
fn a_name_flag_with_its_value_attached_is_an_unknown_option() {
    let fixture = Fixture::new();
    for (arguments, stderr) in [
        (
            &["-p", "-ntt", "hello"][..],
            "Error: Unknown option: -ntt\n",
        ),
        (&["-nfoo"], "Error: Unknown option: -nfoo\n"),
        (&["-n=x", "hello"], "Error: Unknown option: -n=x\n"),
        (&["-no-tools"], "Error: Unknown option: -no-tools\n"),
        (&["-pnt", "hello"], "Error: Unknown option: -pnt\n"),
        (&["resume", "-ntb"], "Error: Unknown option: -ntb\n"),
        (
            &["-ntt", "-x", "--foo", "-nfoo"],
            "Error: Unknown option: -ntt\nError: Unknown option: -x\nError: Unknown option: -nfoo\n",
        ),
        (&["-ntt", "--help"], "Error: Unknown option: -ntt\n"),
        // Before another subcommand too, where it would have been the name.
        (&["-ntt", "status"], "Error: Unknown option: -ntt\n"),
    ] {
        fixture.refused(arguments, stderr);
    }
}

/// Other commands keep clap's own error and its exit code 2, and so do the
/// chat options' conflicts.
#[test]
fn other_commands_and_conflicts_keep_the_parsers_error() {
    let fixture = Fixture::new();
    for (arguments, error) in [
        (&["status", "--foo"][..], "unexpected argument '--foo'"),
        (&["session", "list", "-x"], "unexpected argument '-x'"),
        (
            &["session", "rename"],
            "required arguments were not provided",
        ),
        (
            &["--resume", "--continue"],
            "'--resume' cannot be used with '--continue'",
        ),
        (
            &["--no-session", "-c"],
            "'--ephemeral' cannot be used with '--continue'",
        ),
        (&["-c", "-r"], "'--continue' cannot be used with '--resume'"),
        (
            &["--ephemeral", "-c"],
            "'--ephemeral' cannot be used with '--continue'",
        ),
        (
            &["--session", "abc", "-c"],
            "'--session <PATH|ID>' cannot be used with '--continue'",
        ),
        (
            &["--no-session", "--session", "abc"],
            "'--ephemeral' cannot be used with '--session <PATH|ID>'",
        ),
        // The chat flags after another subcommand, where they are not its
        // options.
        (
            &["session", "list", "--model", "x"],
            "unexpected argument '--model'",
        ),
        (
            &["session", "list", "--no-mcp"],
            "unexpected argument '--no-mcp'",
        ),
        (&["resume", "not-an-id"], "invalid value 'not-an-id'"),
        (
            &["--export", "a.jsonl", "--fork", "b"],
            "cannot be used with '--fork <PATH|ID>'",
        ),
        // More options the parser refuses than the CLI looks for.
        (&["-x"; 65][..], "unexpected argument '-x'"),
    ] {
        let output = fixture.run(arguments);
        assert_eq!(output.status.code(), Some(2), "{arguments:?}: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.starts_with("error: "), "{arguments:?}: {stderr}");
        assert!(stderr.contains(error), "{arguments:?}: {stderr}");
        assert_eq!(
            fixture.listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "{arguments:?}"
        );
    }
}

#[test]
fn bare_words_and_attachments_print_exactly_the_long_help_without_opening_a_chat() {
    let fixture = Fixture::new();
    let directory = fixture.directory.path();
    let help = fixture.run(&["--help"]);
    assert!(help.status.success() && !help.stdout.is_empty());
    std::fs::write(directory.join("file"), "private attachment").unwrap();
    for arguments in [
        &["random", "text"][..],
        &["random text"],
        &["please", "clean"],
        &["@file"],
        &["@missing-file", "read this"],
    ] {
        let output = fixture.run(arguments);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        assert_eq!(output.stdout, help.stdout, "{arguments:?}");
        assert!(output.stderr.is_empty(), "{arguments:?}: {output:?}");
        assert_eq!(
            fixture.listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "{arguments:?}"
        );
        assert_eq!(std::fs::read_dir(directory).unwrap().count(), 2);
        assert_eq!(
            std::fs::read(directory.join("file")).unwrap(),
            b"private attachment"
        );
    }
}

/// The help and the version still print when the chat flags are valid.
#[test]
fn the_help_and_the_version_print_without_a_refused_option() {
    let fixture = Fixture::new();
    for arguments in [
        &["--help"][..],
        &["-n", "x", "-h"],
        &["--version"],
        &["--offline", "--help"],
        &["-ne", "-ns", "-np", "-nc", "--help"],
        &["continue", "-ne", "-ns", "-np", "-nc", "--help"],
        &["resume", "--offline", "--help"],
        &["continue", "--offline", "--help"],
        &["rpc", "--offline", "--help"],
    ] {
        let output = fixture.run(arguments);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{arguments:?}: {output:?}");
        assert!(!output.stdout.is_empty(), "{arguments:?}");
    }
    let help = String::from_utf8(fixture.run(&["--help"]).stdout).unwrap();
    for line in [
        "--offline",
        "-e, --extension <PATH>",
        "--no-extensions",
        "--skill <PATH>",
        "--no-skills",
        "--prompt-template <PATH>",
        "--no-prompt-templates",
        "--no-context-files",
        "--system-prompt <TEXT_OR_FILE>",
        "--append-system-prompt <TEXT_OR_FILE>",
        "-n, --name <NAME>",
        "-r, --resume",
        "-c, --continue",
        "[alias: --no-session]",
        "--session <PATH|ID>\n          Open a session by file path or full/partial ID\n",
        "--fork <PATH|ID>\n          Fork a session by file path or full/partial ID into the current directory\n",
        "--tools <TOOLS>\n          Comma-separated allowlist of tool names or patterns (*) to enable (-t). \
         Only +name/-name entries add to or remove from the defaults\n",
        "--exclude-tools <TOOLS>\n          Comma-separated denylist of tool names or patterns (*) to disable \
         (-xt). Applies to all tools, MCP tools included\n",
        "--no-tools\n          Disable all tools by default (built-in and extension) (-nt)\n",
        "--no-builtin-tools\n          Disable built-in tools by default but keep extension/custom tools \
         enabled (-nbt)\n",
        "--no-mcp\n          Disable MCP servers and their tools\n",
        "--models <PATTERNS>\n          Comma-separated model patterns for Ctrl+P cycling.",
    ] {
        assert!(help.contains(line), "{line}: {help}");
    }
}

/// `quip session tools --help` describes its tool options in the reference
/// CLI's words, `--exclude-tools` covering MCP tools too.
#[test]
fn the_session_tools_help_says_exclude_tools_covers_every_tool() {
    let fixture = Fixture::new();
    let output = fixture.run(&["session", "tools", "--help"]);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let help = String::from_utf8(output.stdout).unwrap();
    for line in [
        "--tools <TOOLS>\n          Comma-separated allowlist of tool names or patterns (*) to enable (-t). \
         Only +name/-name entries add to or remove from the defaults\n",
        "--exclude-tools <TOOLS>\n          Comma-separated denylist of tool names or patterns (*) to disable. \
         Applies to all tools, MCP tools included\n",
        "--no-mcp\n          Disable MCP servers and their tools\n",
    ] {
        assert!(help.contains(line), "{line}: {help}");
    }
    assert_eq!(
        fixture.listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

/// Another subcommand refuses the chat flags, and a chat alias.
#[test]
fn another_subcommand_refuses_the_chat_flags_and_aliases() {
    let fixture = Fixture::new();
    for (arguments, stderr) in [
        (
            &["-n", "x", "status"][..],
            "quip: chat flags apply to chat commands only\n",
        ),
        (
            &["--model", "x", "session", "list"],
            "quip: chat flags apply to chat commands only\n",
        ),
        (
            &["--no-mcp", "session", "list"],
            "quip: chat flags apply to chat commands only\n",
        ),
        (
            &["-e", "foo", "session", "list"],
            "quip: chat flags apply to chat commands only\n",
        ),
        (
            &["-c", "status"],
            "quip: choose a chat alias or a subcommand, not both\n",
        ),
        (
            &["--no-session", "status"],
            "quip: choose a chat alias or a subcommand, not both\n",
        ),
    ] {
        fixture.refused(arguments, stderr);
    }
}

/// `-r` opens the picker, which needs the terminal, so print mode refuses it
/// with a prompt before the daemon is asked.
#[test]
fn the_picker_flag_is_refused_in_print_mode() {
    let fixture = Fixture::new();
    for arguments in [&["-p", "-r", "hi"][..], &["--print", "--resume", "hi"]] {
        fixture.refused(
            arguments,
            "quip: the session picker needs a terminal; use --session ID for print mode\n",
        );
    }
}

/// `--fork` refuses every other way to choose the chat, in any spelling and
/// also when the parser refuses those together, and an empty `--fork` or
/// `--session`, in the reference CLI's words and before the daemon is asked.
/// The version still prints first.
#[test]
fn a_fork_refuses_other_choices_and_empty_values_before_the_daemon() {
    let fixture = Fixture::new();
    for (arguments, stderr) in [
        (
            &["--fork", "a", "--session", "b"][..],
            "Error: --fork cannot be combined with --session\n",
        ),
        (
            &["-p", "--fork", "a", "-c", "hi"],
            "Error: --fork cannot be combined with --continue\n",
        ),
        (
            &["--fork", "a", "--session", "b", "--resume"],
            "Error: --fork cannot be combined with --session, --resume\n",
        ),
        (
            &["--no-session", "--fork", "a"],
            "Error: --fork cannot be combined with --no-session\n",
        ),
        (
            &["resume", "--fork", "a"],
            "Error: --fork cannot be combined with --resume\n",
        ),
        (
            &["--fork", "a", "continue", "-n", "x"],
            "Error: --fork cannot be combined with --continue\n",
        ),
        (
            &["--fork", "a", "--session", "b", "--help"],
            "Error: --fork cannot be combined with --session\n",
        ),
        (
            &["--fork", "a", "-r", "--foo"],
            "Error: --fork cannot be combined with --resume\n",
        ),
        (
            &["--fork", "a", "-n", "", "--session", "b"],
            "Error: --name requires a non-empty value\n",
        ),
        (&["--fork", ""], "Error: --fork requires a session ID\n"),
        (
            &["-p", "--session", "", "hi"],
            "Error: --session requires a session ID\n",
        ),
        (
            &["--fork", "a", "status"],
            "quip: chat flags apply to chat commands only\n",
        ),
        (
            &["--session", "a", "status"],
            "quip: choose a chat alias or a subcommand, not both\n",
        ),
        // The reference CLI checks `--fork` only once the command line
        // parsed, so a short option it cannot read, or `--name` without
        // its value, is the only error, also next to options the parser
        // refuses together.
        (&["--fork", "a", "-r", "-x"], "Error: Unknown option: -x\n"),
        (
            &["--fork", "a", "-r", "-n"],
            "Error: --name requires a value\n",
        ),
        (
            &["--fork", "a", "--session", "b", "--resume", "-x"],
            "Error: Unknown option: -x\n",
        ),
        (
            &["--fork", "a", "--session", "b", "--resume", "--foo"],
            "Error: --fork cannot be combined with --session, --resume\n",
        ),
    ] {
        fixture.refused(arguments, stderr);
    }
    let output = fixture.run(&["--fork", "a", "--session", "b", "--version"]);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn an_invalid_session_id_or_ambiguous_choice_is_refused_locally() {
    let fixture = Fixture::new();
    for id in ["", "-a", "a.", "_b", "a/b", "a b", "💡"] {
        fixture.refused(&["--session-id", id], "Error: Session id must be non-empty, contain only alphanumeric characters, '-', '_', and '.', and start and end with an alphanumeric character\n");
    }
    for (choice, flag) in [
        (&["--session", "abc"][..], "--session"),
        (&["-c"], "--continue"),
        (&["resume"], "--resume"),
        (&["rpc", "--continue"], "--continue"),
    ] {
        let mut args = vec!["--session-id", "a"];
        args.extend_from_slice(choice);
        fixture.refused(
            &args,
            &format!("Error: --session-id cannot be combined with {flag}\n"),
        );
    }
}
