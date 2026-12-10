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

/// Writes each diagnostic to stderr, colored as Pi colors it when stderr is
/// a terminal and `NO_COLOR` is unset or empty.
pub fn print(diagnostics: &[Diagnostic]) {
    if diagnostics.is_empty() {
        return;
    }
    let color = std::io::stderr().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    let mut stderr = std::io::stderr().lock();
    for diagnostic in diagnostics {
        let _ = writeln!(stderr, "{}", styled(diagnostic, color));
    }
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
    // chalk's red and yellow, closed with the default foreground.
    let code = match diagnostic.kind {
        DiagnosticKind::Error => 31,
        DiagnosticKind::Warning => 33,
    };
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
}
