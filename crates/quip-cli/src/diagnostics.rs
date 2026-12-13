//! The upstream argument and startup diagnostics: `Error: <msg>` in red and
//! `Warning: <msg>` in yellow on stderr, one per line. Any error ends the
//! process with exit code 1 before a chat opens or the terminal changes.

use crate::argv::Refused;
use quip_runtime::chat_setup::{Diagnostic, DiagnosticKind};
use std::{
    error::Error,
    fmt,
    io::{IsTerminal, Write},
};

/// Diagnostics that include at least one error. `main` prints every line
/// in order, and exits 1.
#[derive(Debug)]
pub struct CliDiagnostics(Vec<Diagnostic>);

impl CliDiagnostics {
    pub fn print(&self) {
        print(&self.0);
    }
}

impl fmt::Display for CliDiagnostics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, diagnostic) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str("\n")?;
            }
            f.write_str(&line(diagnostic))?;
        }
        Ok(())
    }
}

impl Error for CliDiagnostics {}

/// Prints warnings now and returns the whole list as an error when it holds
/// an error, so the caller stops before doing anything else.
pub fn report(diagnostics: Vec<Diagnostic>) -> Result<(), CliDiagnostics> {
    if diagnostics
        .iter()
        .any(|diagnostic| diagnostic.kind == DiagnosticKind::Error)
    {
        return Err(CliDiagnostics(diagnostics));
    }
    print(&diagnostics);
    Ok(())
}

/// Warnings the terminal shows itself, after the first chat it shows.
/// Those it was not handed with [`Deferred::take`], because the process
/// stopped before the terminal started, print on stderr when this is
/// dropped, before the error that stopped it. A caller that ends the process
/// with [`std::process::exit`] drops this first. Once handed over, a
/// warning shows only with a chat: a terminal that exits before it shows
/// one, as when the startup picker is cancelled, shows none, as the
/// reference reports its diagnostics only once it has a session.
#[derive(Debug)]
pub struct Deferred(Vec<Diagnostic>);

impl Deferred {
    /// The warnings' texts, for the terminal to show.
    pub fn take(mut self) -> Vec<String> {
        std::mem::take(&mut self.0)
            .into_iter()
            .map(|warning| warning.message)
            .collect()
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        print(&self.0);
    }
}

/// As [`report`], but the warnings wait in a [`Deferred`] instead of
/// printing now.
pub fn defer(diagnostics: Vec<Diagnostic>) -> Result<Deferred, CliDiagnostics> {
    if diagnostics
        .iter()
        .any(|diagnostic| diagnostic.kind == DiagnosticKind::Error)
    {
        return Err(CliDiagnostics(diagnostics));
    }
    Ok(Deferred(diagnostics))
}

/// The diagnostics of a chat command line from which clap refused the
/// options in `refused`, as the reference CLI reports such options, after
/// the chat flags' own diagnostics in `flags`.
///
/// A short option the command does not define, or one without its value,
/// gives `Unknown option: -x` each time, the latter as typed, as in
/// `Unknown option: -xt` or `Unknown option: -pt`. `-n` or `--name` without
/// its value gives
/// `--name requires a value`, and `--tui-mode` without a value or with
/// another gives its own error. These follow `flags`. Long options the
/// command does not define, or that lack their value, give one error that
/// names each once, `Unknown option: --a` or `Unknown options: --a, --b`,
/// last, and only when nothing before it is an error, as the reference
/// checks them only once the rest of the command line passed.
pub fn with_refused(flags: Vec<Diagnostic>, refused: Vec<Refused>) -> Vec<Diagnostic> {
    with_refused_then(flags, refused, Vec::new)
}

/// As [`with_refused`], with the diagnostics `later` gives between the
/// refused options and the long ones, and only when nothing before them is
/// an error, as the reference CLI checks `--fork` against the other ways to
/// choose a chat only once it parsed the command line without an error.
pub fn with_refused_then(
    mut flags: Vec<Diagnostic>,
    refused: Vec<Refused>,
    later: impl FnOnce() -> Vec<Diagnostic>,
) -> Vec<Diagnostic> {
    let mut long = Vec::new();
    for option in refused {
        let message = match option {
            Refused::MissingValue(flag) if flag == "--name" || flag == "-n" => {
                "--name requires a value".to_owned()
            }
            Refused::MissingValue(flag) if flag == "--mode" => {
                "--mode requires text, json, or rpc".to_owned()
            }
            Refused::InvalidValue { flag, value } if flag == "--mode" => {
                format!(r#"Invalid mode "{value}". Valid values: text, json, rpc"#)
            }
            Refused::MissingValue(flag) if flag == "--tui-mode" => {
                "--tui-mode requires regular or fullscreen".to_owned()
            }
            Refused::InvalidValue { flag, value } if flag == "--tui-mode" => {
                format!("Invalid TUI mode \"{value}\". Valid values: regular, fullscreen")
            }
            Refused::InvalidValue { flag, value } => {
                format!("Invalid value \"{value}\" for {flag}")
            }
            Refused::Unknown(flag) | Refused::MissingValue(flag) => {
                if flag.starts_with("--") {
                    if !long.contains(&flag) {
                        long.push(flag);
                    }
                    continue;
                }
                format!("Unknown option: {flag}")
            }
        };
        flags.push(Diagnostic::error(message));
    }
    let stopped = |flags: &[Diagnostic]| {
        flags
            .iter()
            .any(|diagnostic| diagnostic.kind == DiagnosticKind::Error)
    };
    if !stopped(&flags) {
        flags.extend(later());
    }
    if !stopped(&flags) && !long.is_empty() {
        let plural = if long.len() == 1 { "" } else { "s" };
        flags.push(Diagnostic::error(format!(
            "Unknown option{plural}: {}",
            long.join(", ")
        )));
    }
    flags
}

/// Writes each diagnostic to stderr, colored when stderr is
/// a terminal and `NO_COLOR` is unset or empty.
pub fn print(diagnostics: &[Diagnostic]) {
    if diagnostics.is_empty() {
        return;
    }
    let color = color();
    let mut stderr = std::io::stderr().lock();
    for diagnostic in diagnostics {
        let _ = writeln!(stderr, "{}", styled(diagnostic, color));
    }
}

/// A startup failure printed as it is, in red on stderr, before it
/// exits 1: a message with its own `Error: ` prefix or none, possibly over
/// several lines. `main` prints it and exits 1.
#[derive(Debug)]
pub struct Failure {
    message: String,
    missing_session: bool,
}

impl Failure {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            missing_session: false,
        }
    }

    pub fn no_session(reference: &str) -> Self {
        Self {
            message: format!("No session found matching '{reference}'"),
            missing_session: true,
        }
    }

    pub fn missing_session(&self) -> bool {
        self.missing_session
    }

    /// The text when the working directory was removed under the process.
    pub fn missing_process_cwd() -> Self {
        Self::new(
            "Error: The current working directory no longer exists. Change to an existing directory and try again.",
        )
    }

    pub fn print(&self) {
        let _ = writeln!(std::io::stderr().lock(), "{}", self.styled(color()));
    }

    /// Each line is colored on its own, as chalk colors a message with line breaks.
    fn styled(&self, color: bool) -> String {
        let text = crate::terminal_safe(&self.message);
        if !color {
            return text;
        }
        text.split('\n')
            .map(|line| colored(line, 31))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for Failure {}

/// Stderr is colored when it is a terminal and `NO_COLOR` is unset or empty.
fn color() -> bool {
    std::io::stderr().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
}

/// The printed text. Control characters in a message, which can come from
/// a flag value, are escaped so they cannot drive the terminal.
fn line(diagnostic: &Diagnostic) -> String {
    crate::terminal_safe(&diagnostic.to_string())
}

fn styled(diagnostic: &Diagnostic, color: bool) -> String {
    let text = line(diagnostic);
    if !color {
        return text;
    }
    let code = match diagnostic.kind {
        DiagnosticKind::Error => 31,
        DiagnosticKind::Warning => 33,
    };
    colored(&text, code)
}

/// chalk's red (31) or yellow (33), closed with the default foreground.
fn colored(text: &str, code: u8) -> String {
    format!("\u{1b}[{code}m{text}\u{1b}[39m")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_use_upstream_prefixes_colors_and_escape_controls() {
        let error = Diagnostic::error("Model \"x\u{1b}[2J\" not found.");
        let warning = Diagnostic::warning("Invalid thinking level \"y\".");
        assert_eq!(
            styled(&error, false),
            "Error: Model \"x\\u{1b}[2J\" not found."
        );
        assert_eq!(
            styled(&warning, true),
            "\u{1b}[33mWarning: Invalid thinking level \"y\".\u{1b}[39m"
        );
        assert_eq!(
            styled(&error, true),
            "\u{1b}[31mError: Model \"x\\u{1b}[2J\" not found.\u{1b}[39m"
        );
    }

    #[test]
    fn only_an_error_stops() {
        assert!(report(vec![Diagnostic::warning("w")]).is_ok());
        let stopped = report(vec![Diagnostic::warning("w"), Diagnostic::error("e")]).unwrap_err();
        assert_eq!(stopped.to_string(), "Warning: w\nError: e");
    }

    fn texts(diagnostics: Vec<Diagnostic>) -> Vec<String> {
        diagnostics.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn refused_options_read_as_the_reference_reports_them() {
        let unknown = |flag: &str| Refused::Unknown(flag.into());
        let missing = |flag: &str| Refused::MissingValue(flag.into());
        assert_eq!(
            texts(with_refused(Vec::new(), vec![unknown("--foo")])),
            ["Error: Unknown option: --foo"]
        );
        // Long options together, each once, after the other errors' check.
        assert_eq!(
            texts(with_refused(
                vec![Diagnostic::warning("w")],
                vec![unknown("--foo"), missing("--model"), unknown("--foo")],
            )),
            ["Warning: w", "Error: Unknown options: --foo, --model"]
        );
        // Short options each, in order, and then no long ones.
        assert_eq!(
            texts(with_refused(
                Vec::new(),
                vec![
                    unknown("-x"),
                    unknown("--foo"),
                    missing("-t"),
                    unknown("-x"),
                    missing("-xt"),
                    missing("-pn"),
                ],
            )),
            [
                "Error: Unknown option: -x",
                "Error: Unknown option: -t",
                "Error: Unknown option: -x",
                "Error: Unknown option: -xt",
                "Error: Unknown option: -pn",
            ]
        );
        // A short one after another error too.
        assert_eq!(
            texts(with_refused(
                vec![Diagnostic::error("-t: bad")],
                vec![missing("-xt"), missing("--exclude-tools")],
            )),
            ["Error: -t: bad", "Error: Unknown option: -xt"]
        );
        assert_eq!(
            texts(with_refused(
                vec![Diagnostic::error("--tools: bad")],
                vec![unknown("--foo")],
            )),
            ["Error: --tools: bad"]
        );
        assert_eq!(
            texts(with_refused(
                Vec::new(),
                vec![
                    missing("--name"),
                    missing("-n"),
                    missing("--tui-mode"),
                    Refused::InvalidValue {
                        flag: "--tui-mode".into(),
                        value: "wide".into(),
                    },
                ],
            )),
            [
                "Error: --name requires a value",
                "Error: --name requires a value",
                "Error: --tui-mode requires regular or fullscreen",
                "Error: Invalid TUI mode \"wide\". Valid values: regular, fullscreen",
            ]
        );
        assert!(with_refused(Vec::new(), Vec::new()).is_empty());
    }

    #[test]
    fn deferred_warnings_wait_for_the_terminal_and_an_error_still_stops() {
        let deferred = defer(vec![Diagnostic::warning("w"), Diagnostic::warning("v")]).unwrap();
        assert_eq!(deferred.take(), ["w", "v"]);
        let stopped = defer(vec![Diagnostic::warning("w"), Diagnostic::error("e")]).unwrap_err();
        assert_eq!(stopped.to_string(), "Warning: w\nError: e");
        assert!(defer(Vec::new()).unwrap().take().is_empty());
    }

    #[test]
    fn failures_color_each_line_as_chalk_does_and_exit_1() {
        let failure = Failure::new("first /tmp/\u{1b}[2J\nsecond");
        assert_eq!(failure.styled(false), "first /tmp/\\u{1b}[2J\nsecond");
        assert_eq!(
            failure.styled(true),
            "\u{1b}[31mfirst /tmp/\\u{1b}[2J\u{1b}[39m\n\u{1b}[31msecond\u{1b}[39m"
        );
        assert_eq!(
            Failure::missing_process_cwd().styled(true),
            "\u{1b}[31mError: The current working directory no longer exists. Change to an existing directory and try again.\u{1b}[39m"
        );
        let error: Box<dyn Error> = Box::new(failure);
        assert_eq!(
            crate::exit::code_for(error.as_ref()),
            crate::exit::ExitCode::Error
        );
    }
}
