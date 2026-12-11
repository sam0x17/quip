//! `quip session refresh-env`: bind a chat to this terminal's environment.
//!
//! The command captures this process's environment into a new snapshot and
//! asks the daemon to bind the chat to it from its next turn. The daemon
//! checks the snapshot before the change commits. A refusal that shows the
//! change did not commit deletes the new snapshot; after a lost reply or a
//! timeout the same command is sent again, and a change that had committed
//! answers with its receipt. A snapshot is never deleted while the outcome is
//! unknown; `quip env purge` removes what is left.

use crate::exit::{CliExit, ExitCode};
use clap::Args;
use quip_runtime::{Client, EnvironmentStore, NameDiff, RuntimeError, RuntimePaths};
use quip_types::*;
use std::{
    error::Error,
    ffi::OsString,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Set in the environment of the processes a chat's tools start.
const TOOL_PROCESS: &str = "QUIP_TOOL_PROCESS";
/// How many times a request whose outcome is unknown is sent.
const ATTEMPTS: usize = 3;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_DELAY: Duration = Duration::from_millis(250);

pub const AFTER_HELP: &str = "\
The chat runs with the new environment from its next turn, `!` command or goal \
step; a turn already running keeps the environment it started with. Agent chats \
that still share the chat's previous snapshot are rebound with it, and with \
--cwd those that work in the chat's previous directory move with it, unless \
--no-descendants is given. --cwd changes the chat's stored directory for good \
and clears a directory override.

--dry-run captures and sends nothing. It prints the names of the variables a \
refresh would add, remove or change, never their values.";

#[derive(Args, Debug)]
pub struct RefreshEnvArgs {
    /// The chat to bind.
    pub id: SessionId,
    /// Move the chat to this existing directory for good.
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// The chat's metadata revision to expect; read from the daemon when omitted.
    #[arg(long)]
    pub revision: Option<Revision>,
    /// Leave the chat's agent chats on their snapshot and directory.
    #[arg(long)]
    pub no_descendants: bool,
    /// Print which variable names a refresh would change, and change nothing.
    #[arg(long)]
    pub dry_run: bool,
}

pub async fn run(paths: &RuntimePaths, args: RefreshEnvArgs) -> Result<()> {
    // A tool's process carries the chat's tool environment, not the user's.
    if std::env::var_os(TOOL_PROCESS).is_some() {
        return Err(CliExit::new(
            ExitCode::Blocked,
            "run quip session refresh-env from your own terminal",
        )
        .into());
    }
    let cwd = args.cwd.as_deref().map(canonical_directory).transpose()?;
    let mut client = crate::exit::connect(paths).await?;
    if args.dry_run {
        let session = get_session(&mut client, args.id).await?;
        let report = dry_run(&EnvironmentStore::open(&paths.state)?, &session);
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let expected_revision = match args.revision {
        Some(revision) => revision,
        None => get_session(&mut client, args.id).await?.metadata_revision,
    };
    let store = EnvironmentStore::open(&paths.state)?;
    let environment = store.capture_current()?;
    let request = CommandRequest::new(Command::RefreshSessionEnvironment {
        session_id: args.id,
        expected_revision,
        environment,
        cwd,
        descendants: !args.no_descendants,
    });
    match send(paths, client, &request).await {
        Sent::Receipt(result) => {
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
        Sent::Refused(error) => {
            // Nothing refers to the snapshot; a failure leaves it to purge.
            let _ = store.discard(environment);
            Err(refusal(error))
        }
        Sent::Unknown { error, unreachable } => Err(CliExit::new(
            if unreachable {
                ExitCode::Unreachable
            } else {
                ExitCode::Error
            },
            format!(
                "the refresh of chat {} is unconfirmed ({error}); check `quip session show {}` before refreshing again",
                args.id, args.id
            ),
        )
        .into()),
    }
}

/// The canonical path of an existing directory, as the daemon requires.
fn canonical_directory(path: &Path) -> Result<String> {
    let canonical = std::fs::canonicalize(path).map_err(|error| {
        let code = if error.kind() == std::io::ErrorKind::NotFound {
            ExitCode::NotFound
        } else {
            ExitCode::Error
        };
        CliExit::new(
            code,
            format!(
                "--cwd {}: {error}",
                crate::terminal_safe(&path.display().to_string())
            ),
        )
    })?;
    if !canonical.is_dir() {
        return Err(CliExit::new(
            ExitCode::Usage,
            format!(
                "--cwd {} is not a directory",
                crate::terminal_safe(&path.display().to_string())
            ),
        )
        .into());
    }
    canonical.into_os_string().into_string().map_err(|_| {
        CliExit::new(
            ExitCode::Usage,
            "--cwd must name a directory by a UTF-8 path",
        )
        .into()
    })
}

async fn get_session(client: &mut Client, id: SessionId) -> Result<Session> {
    match client
        .request(ClientAction::GetSession { session_id: id })
        .await
    {
        Ok(ServerResult::Session(session)) => Ok(session),
        Ok(_) => Err("daemon returned the wrong result type".into()),
        Err(RuntimeError::Remote(error)) => Err(refusal(error)),
        Err(error) => Err(error.into()),
    }
}

enum Sent {
    Receipt(Box<ServerResult>),
    /// The daemon refused the request, so it did not commit.
    Refused(ProtocolError),
    /// No answer said whether the request committed.
    Unknown {
        error: String,
        unreachable: bool,
    },
}

/// Send `request`, and send it again under the same command ID while the
/// outcome is unknown: a lost connection, a timeout, a busy daemon or an
/// internal error.
async fn send(paths: &RuntimePaths, client: Client, request: &CommandRequest) -> Sent {
    let mut client = Some(client);
    let mut failure = (String::new(), false);
    // Whether an earlier attempt reached the daemon and its outcome stayed
    // unknown: a lost reply, a timeout, a busy daemon or an internal error.
    let mut unanswered = false;
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(RETRY_DELAY).await;
        }
        let mut connection = match client.take() {
            Some(connection) => connection,
            None => match Client::connect(paths).await {
                Ok(connection) => connection,
                Err(error) => {
                    failure = (error.to_string(), crate::exit::is_no_daemon(&error));
                    continue;
                }
            },
        };
        let action = ClientAction::SessionEnvironment(Box::new(request.clone()));
        match tokio::time::timeout(REQUEST_TIMEOUT, connection.request(action)).await {
            Ok(Ok(result)) => return Sent::Receipt(Box::new(result)),
            Ok(Err(RuntimeError::Remote(error))) if definite(&error, unanswered) => {
                return Sent::Refused(error);
            }
            // A daemon on another build, as after a restart into an update,
            // cannot read the retry, and sending it again changes nothing.
            Ok(Err(RuntimeError::Remote(error))) if quip_runtime::refused_unread(&error) => {
                return Sent::Unknown {
                    error: RuntimeError::Remote(error).to_string(),
                    unreachable: false,
                };
            }
            Ok(Err(error)) => failure = (error.to_string(), false),
            Err(_) => failure = ("the daemon did not answer in time".into(), false),
        }
        unanswered = true;
    }
    let (error, unreachable) = failure;
    Sent::Unknown { error, unreachable }
}

/// Whether a refusal shows that the refresh did not commit. The daemon looks
/// the command up before it checks it, and the journal never runs a command
/// ID twice, so a failed check, a revision conflict or an unknown chat means
/// that no attempt committed. A daemon that cannot read the request (another
/// protocol version, an action it cannot decode) refuses before that lookup,
/// so its refusal is definite only while no earlier attempt went
/// `unanswered`.
fn definite(error: &ProtocolError, unanswered: bool) -> bool {
    match error.code {
        ErrorCode::InvalidRequest
        | ErrorCode::Conflict
        | ErrorCode::NotFound
        | ErrorCode::VersionMismatch => !(unanswered && quip_runtime::refused_unread(error)),
        ErrorCode::Busy | ErrorCode::Internal => false,
    }
}

/// A daemon refusal as this command exits with it: 7 for an unknown chat,
/// 3 for any other refusal.
fn refusal(error: ProtocolError) -> Box<dyn Error> {
    let code = match error.code {
        ErrorCode::NotFound => ExitCode::NotFound,
        ErrorCode::InvalidRequest | ErrorCode::Conflict | ErrorCode::VersionMismatch => {
            ExitCode::Blocked
        }
        ErrorCode::Busy | ErrorCode::Internal => ExitCode::Error,
    };
    CliExit::new(code, error.message).into()
}

/// What a refresh would change, by variable name, from this process's
/// environment. A chat without a readable snapshot reports why, and every
/// name a refresh would capture as added.
fn dry_run(store: &EnvironmentStore, session: &Session) -> serde_json::Value {
    let current: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let compared = match session.environment {
        None => Err(EnvironmentProblem::NotBound),
        Some(id) => store
            .diff_names(id, current.clone())
            .map_err(|error| EnvironmentStore::problem(&error)),
    };
    let (diff, problem) = match compared {
        Ok(diff) => (diff, None),
        Err(problem) => (
            NameDiff {
                current: current.len(),
                added: current.into_iter().map(|(name, _)| name).collect(),
                ..NameDiff::default()
            },
            Some(problem),
        ),
    };
    let mut added = names(&diff.added);
    // `vars_os` is unordered; the snapshot's lists are sorted already.
    added.sort();
    let mut report = serde_json::json!({
        "session_id": session.id,
        "environment_revision": session.environment_revision(),
        "variables": {
            "snapshot": problem.is_none().then_some(diff.snapshot),
            "terminal": diff.current,
        },
        "added": added,
        "removed": names(&diff.removed),
        "changed": names(&diff.changed),
    });
    if let Some(problem) = problem {
        report["problem"] = serde_json::json!(problem);
    }
    report
}

/// Names as text: invalid UTF-8 is replaced and control characters are
/// escaped, so a name cannot drive the terminal.
fn names(names: &[OsString]) -> Vec<String> {
    names
        .iter()
        .map(|name| crate::terminal_safe(&String::from_utf8_lossy(name.as_bytes())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_refusals_made_before_a_commit_are_definite() {
        for (code, definite_refusal, exit) in [
            (ErrorCode::InvalidRequest, true, ExitCode::Blocked),
            (ErrorCode::Conflict, true, ExitCode::Blocked),
            (ErrorCode::NotFound, true, ExitCode::NotFound),
            (ErrorCode::VersionMismatch, true, ExitCode::Blocked),
            (ErrorCode::Busy, false, ExitCode::Error),
            (ErrorCode::Internal, false, ExitCode::Error),
        ] {
            let error = ProtocolError::new(code, "refused");
            assert_eq!(definite(&error, false), definite_refusal, "{code:?}");
            // The daemon read the request, so an unanswered attempt before
            // it would have been replayed.
            if code != ErrorCode::VersionMismatch {
                assert_eq!(definite(&error, true), definite_refusal, "{code:?}");
            }
            let refused = refusal(error);
            assert_eq!(crate::exit::code_for(refused.as_ref()), exit, "{code:?}");
            assert_eq!(refused.to_string(), "refused");
        }
    }

    #[test]
    fn a_daemon_that_cannot_read_a_retry_leaves_an_unanswered_attempt_unknown() {
        for error in [
            ProtocolError::new(ErrorCode::VersionMismatch, "protocol 5 is unsupported"),
            ProtocolError::new(
                ErrorCode::InvalidRequest,
                "the daemon cannot read this request (unknown variant)",
            ),
        ] {
            assert!(definite(&error, false), "{error}");
            assert!(!definite(&error, true), "{error}");
        }
    }

    #[test]
    fn names_are_lossy_and_terminal_safe() {
        use std::os::unix::ffi::OsStringExt;
        assert_eq!(
            names(&[
                OsString::from("PLAIN"),
                OsString::from_vec(vec![b'A', 0xff]),
                OsString::from("ESC\u{1b}[2J\u{9b}"),
            ]),
            ["PLAIN", "A\u{fffd}", "ESC\\u{1b}[2J\\u{9b}"]
        );
    }

    #[test]
    fn a_directory_is_named_by_its_canonical_utf8_path() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(directory.path()).unwrap();
        std::fs::create_dir(canonical.join("inner")).unwrap();
        let file = canonical.join("file");
        std::fs::write(&file, b"").unwrap();
        assert_eq!(
            canonical_directory(&canonical.join("inner/../inner")).unwrap(),
            canonical.join("inner").to_str().unwrap()
        );
        let code =
            |path: &Path| crate::exit::code_for(canonical_directory(path).unwrap_err().as_ref());
        assert_eq!(code(&canonical.join("missing")), ExitCode::NotFound);
        assert_eq!(code(&file), ExitCode::Usage);
    }
}
