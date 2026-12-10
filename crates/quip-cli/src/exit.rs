//! The CLI-wide exit codes, shared by every command.
//!
//! Print mode keeps its own meanings for 2 to 5 (paused, blocked,
//! interrupted, cancelled); 3 means blocked or unusable everywhere.

use crate::print::PrintExitError;
use std::{error::Error, fmt};

/// Process exit codes. `ChoiceNeeded`, `Unreachable` and `AuthRejected`
/// are reserved for interchange import and export and for external providers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ExitCode {
    /// Done.
    Ok,
    /// An error, with a message on stderr.
    Error,
    /// A usage error (clap); in print mode, the run paused.
    Usage,
    /// Blocked or unusable: the daemon refused, or the target cannot be used.
    Blocked,
    /// Print mode only: the run was interrupted.
    Interrupted,
    /// Print mode only: the run was cancelled.
    Cancelled,
    /// A choice is needed and there is no TTY or `--yes`.
    ChoiceNeeded,
    /// Not found: an external store, a session id or a file.
    NotFound,
    /// A provider endpoint or the daemon is unreachable.
    Unreachable,
    /// A provider rejected the credentials.
    AuthRejected,
    /// This client received Ctrl-C.
    CtrlC,
}

impl ExitCode {
    #[cfg(test)]
    pub const ALL: [Self; 11] = [
        Self::Ok,
        Self::Error,
        Self::Usage,
        Self::Blocked,
        Self::Interrupted,
        Self::Cancelled,
        Self::ChoiceNeeded,
        Self::NotFound,
        Self::Unreachable,
        Self::AuthRejected,
        Self::CtrlC,
    ];

    pub fn code(self) -> i32 {
        match self {
            Self::Ok => 0,
            Self::Error => 1,
            Self::Usage => 2,
            Self::Blocked => 3,
            Self::Interrupted => 4,
            Self::Cancelled => 5,
            Self::ChoiceNeeded => 6,
            Self::NotFound => 7,
            Self::Unreachable => 8,
            Self::AuthRejected => 9,
            Self::CtrlC => 130,
        }
    }
}

/// An error that ends the process with a chosen exit code. `main` prints the
/// message after `quip: ` and exits with the code.
#[derive(Debug)]
pub struct CliExit {
    code: ExitCode,
    message: String,
}

impl CliExit {
    pub fn new(code: ExitCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn code(&self) -> ExitCode {
        self.code
    }
}

impl fmt::Display for CliExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for CliExit {}

/// The exit code for an error returned from a command.
pub fn code_for(error: &(dyn Error + 'static)) -> ExitCode {
    if let Some(exit) = error.downcast_ref::<CliExit>() {
        return exit.code();
    }
    if let Some(print) = error.downcast_ref::<PrintExitError>() {
        return print.exit_code();
    }
    if matches!(
        error.downcast_ref::<quip_models::download::DownloadError>(),
        Some(quip_models::download::DownloadError::Cancelled)
    ) {
        return ExitCode::CtrlC;
    }
    ExitCode::Error
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::RunState;

    #[test]
    fn codes_match_the_documented_table() {
        let codes: Vec<i32> = ExitCode::ALL.iter().map(|code| code.code()).collect();
        assert_eq!(codes, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 130]);
    }

    #[test]
    fn every_cli_exit_keeps_its_code() {
        for code in ExitCode::ALL {
            let error: Box<dyn Error> = Box::new(CliExit::new(code, "message"));
            assert_eq!(code_for(error.as_ref()), code);
            assert_eq!(error.to_string(), "message");
        }
    }

    #[test]
    fn print_states_keep_their_print_mode_codes() {
        let cases = [
            (Some(RunState::Completed), false, ExitCode::Ok),
            (Some(RunState::Paused), false, ExitCode::Usage),
            (Some(RunState::Blocked), false, ExitCode::Blocked),
            (Some(RunState::Interrupted), false, ExitCode::Interrupted),
            (Some(RunState::Cancelled), false, ExitCode::Cancelled),
            (Some(RunState::Running), false, ExitCode::Error),
            (Some(RunState::Waiting), false, ExitCode::Error),
            (None, false, ExitCode::Error),
            (None, true, ExitCode::CtrlC),
            (Some(RunState::Completed), true, ExitCode::CtrlC),
        ];
        for (state, user_interrupt, expected) in cases {
            let error: Box<dyn Error> = Box::new(PrintExitError::for_test(state, user_interrupt));
            assert_eq!(
                code_for(error.as_ref()),
                expected,
                "{state:?} {user_interrupt}"
            );
        }
    }

    #[test]
    fn other_errors_exit_1_and_a_cancelled_download_exits_130() {
        let plain: Box<dyn Error> = "plain".into();
        assert_eq!(code_for(plain.as_ref()), ExitCode::Error);
        let cancelled: Box<dyn Error> = Box::new(quip_models::download::DownloadError::Cancelled);
        assert_eq!(code_for(cancelled.as_ref()), ExitCode::CtrlC);
    }
}
