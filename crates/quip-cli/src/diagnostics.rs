//! Pi's argument and startup diagnostics: `Error: <msg>` in red and
//! `Warning: <msg>` in yellow on stderr, one per line. Any error ends the
//! process with exit code 1 before a chat opens or the terminal changes.

use quip_runtime::chat_setup::{Diagnostic, DiagnosticKind};
use std::{
    error::Error,
    fmt,
    io::{IsTerminal, Write},
};

/// Diagnostics that include at least one error. `main` prints every line
/// in order, as Pi does, and exits 1.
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

/// Writes each diagnostic to stderr, colored as Pi colors it when stderr is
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

/// A startup failure that Pi prints as it is, in red on stderr, before it
/// exits 1: a message with its own `Error: ` prefix or none, possibly over
/// several lines. `main` prints it and exits 1.
#[derive(Debug)]
pub struct Failure(String);

impl Failure {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    /// Pi's text when its working directory was removed under it.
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
        let text = crate::terminal_safe(&self.0);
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
        f.write_str(&self.0)
    }
}

impl Error for Failure {}

/// Pi colors stderr when it is a terminal and `NO_COLOR` is unset or empty.
fn color() -> bool {
    std::io::stderr().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
}

/// The text Pi prints. Control characters in a message, which can come from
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
    fn lines_use_pi_prefixes_colors_and_escape_controls() {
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
