//! `--session` and `--fork`: their checks, and the chat each one opens.
//!
//! A value names a chat by its whole ID or the start of it, or a session
//! file. The chat is found before the model flags resolve, so a value that
//! matches nothing stops the process first, with `No session found matching
//! '<value>'`. Without a daemon, or while one goes away, it is looked up
//! only when it opens, so the flags' errors come first; opening it then
//! waits through an update or restart of the daemon as print mode and the
//! terminal do. A file is imported, and a fork made, only once the prompt is
//! read, so a refused flag or a missing prompt leaves no new chat behind.

use crate::{
    ChatTarget,
    diagnostics::Failure,
    launch_wait::{LaunchWait, is_outage},
};
use quip_runtime::{
    Client, RuntimeError, RuntimePaths,
    chat_setup::Diagnostic,
    daemon_state::is_draining,
    session_reference::{self, Reference},
};
use quip_types::{ClientAction, ServerResult, Session, SessionId};
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    path::{Path, PathBuf},
    time::Duration,
};

/// The ways to choose a chat that the reference CLI refuses next to
/// `--fork`, and whether each was given.
pub struct Choices<'a> {
    pub session: Option<&'a str>,
    pub session_id: Option<&'a str>,
    /// `--continue`, `-c` or the `continue` subcommand.
    pub continue_last: bool,
    /// `--resume`, `-r` or the `resume` subcommand.
    pub resume: bool,
    /// `--no-session` or `--ephemeral`.
    pub ephemeral: bool,
}

/// The session flags' errors, which follow the chat flags' diagnostics:
/// an empty `--fork` or `--session`, and `--fork` next to another way to
/// choose the chat, named as the reference CLI names them.
pub fn diagnostics(fork: Option<&str>, choices: &Choices<'_>) -> Vec<Diagnostic> {
    let mut found = Vec::new();
    for (flag, value) in [("--fork", fork), ("--session", choices.session)] {
        if value == Some("") {
            found.push(Diagnostic::error(format!("{flag} requires a session ID")));
        }
    }
    if fork.is_some_and(|fork| !fork.is_empty()) {
        let given: Vec<&str> = [
            (
                "--session",
                choices.session.is_some_and(|value| !value.is_empty()),
            ),
            ("--continue", choices.continue_last),
            ("--resume", choices.resume),
            ("--no-session", choices.ephemeral),
        ]
        .into_iter()
        .filter_map(|(flag, given)| given.then_some(flag))
        .collect();
        if !given.is_empty() {
            found.push(Diagnostic::error(format!(
                "--fork cannot be combined with {}",
                given.join(", ")
            )));
        }
    }
    if let Some(value) = choices.session_id {
        let conflicts: Vec<_> = [
            ("--session", choices.session.is_some_and(|s| !s.is_empty())),
            ("--continue", choices.continue_last),
            ("--resume", choices.resume),
        ]
        .into_iter()
        .filter_map(|(flag, given)| given.then_some(flag))
        .collect();
        if !conflicts.is_empty() {
            found.push(Diagnostic::error(format!(
                "--session-id cannot be combined with {}",
                conflicts.join(", ")
            )));
        } else if !value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            || !value
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            found.push(Diagnostic::error("Session id must be non-empty, contain only alphanumeric characters, '-', '_', and '.', and start and end with an alphanumeric character"));
        }
    }
    found
}

/// A label is local to the launch directory. Use a domain and a separator
/// that cannot occur in either a path or a label. Native IDs stay literal.
fn native_id(value: &str, cwd: &Path) -> SessionId {
    value.parse().unwrap_or_else(|_| {
        let digest = Sha256::new()
            .chain_update(b"quip/session-id/v1\0")
            .chain_update(cwd.as_os_str().as_encoded_bytes())
            .chain_update(b"\0")
            .chain_update(value.as_bytes())
            .finalize();
        let mut prefix = [0; 16];
        prefix.copy_from_slice(&digest[..16]);
        SessionId::from_digest(prefix)
    })
}

/// Resolve an exact launch choice. Creation remains part of the normal
/// client command with the selected tools, name and captured environment.
pub async fn reserve(
    paths: &RuntimePaths,
    value: Option<&str>,
    target: &mut ChatTarget,
    wait: Option<Duration>,
    daemon: &mut LaunchWait,
) -> Result<Option<SessionId>, Box<dyn Error>> {
    let Some(value) = value else { return Ok(None) };
    let cwd = std::fs::canonicalize(crate::process_cwd()?)?;
    let id = native_id(value, &cwd);
    let mut client = daemon.connect(paths).await?;
    let reference = id.to_string();
    let found = loop {
        match within(
            wait,
            session_reference::resolve(&mut client, &reference, &cwd),
        )
        .await?
        {
            Ok(found) => break found,
            Err(error) if is_outage(&error) => client = daemon.recover(paths, error).await?,
            Err(error) => return Err(daemon.stop(failure(error))),
        }
    };
    daemon.done()?;
    let Some(chat) = found else {
        return Ok(Some(id));
    };
    let reason = if chat.id != id {
        "the daemon returned a different session"
    } else if chat.archived {
        "the chat was deleted"
    } else if !matches!(target, ChatTarget::New) {
        "the session ID is already in use"
    } else if Path::new(&chat.cwd) != cwd || Path::new(chat.effective_cwd()) != cwd {
        "the chat belongs to another directory"
    } else {
        *target = ChatTarget::Resume(Some(id));
        return Ok(None);
    };
    Err(Box::new(Failure::new(format!(
        "Error: --session-id {id}: {reason}"
    ))))
}

/// What a `--session` or `--fork` value named.
#[derive(Debug)]
pub enum Named {
    /// The chat found by its ID or the start of it.
    Chat(Box<Session>),
    /// A chat ID or the start of one, to look up once a daemon runs.
    Later(String),
    File(PathBuf),
}

impl Named {
    /// The chat a value named by its ID, once found, for the checks that
    /// need one before the chat opens.
    pub fn chat(&self) -> Option<&Session> {
        match self {
            Self::Chat(session) => Some(session),
            Self::Later(_) | Self::File(_) => None,
        }
    }
}

/// How long a terminal launch waits for a running daemon to take the
/// lookup's first connection and to answer each of its requests, as long as
/// the terminal waits for each of its own replies, so a daemon that never
/// answers stops the launch with an error rather than leaving it without a
/// word.
pub const TERMINAL_WAIT: Duration = Duration::from_secs(2);

/// What a launch prints when the daemon does not answer the lookup in time.
const TIMED_OUT: &str =
    "Error: daemon connection timed out; run quip restart if the daemon stays unresponsive";

/// Finds the chat `value` names, working in `cwd`, for `--fork` when `fork`
/// is set, waiting at most `wait` for each step when it is given. A file is
/// only named here; it is read when the chat opens. Without a daemon, or
/// when the daemon goes away or drains to stop during the lookup, the chat
/// is looked up when it opens, after the daemon that starts next answers.
pub async fn find(
    paths: &RuntimePaths,
    value: &str,
    cwd: &Path,
    fork: bool,
    wait: Option<Duration>,
) -> Result<Named, Box<dyn Error>> {
    let reference = match Reference::parse(value, cwd) {
        Reference::File(path) => return Ok(Named::File(path)),
        Reference::Chat(reference) => reference,
    };
    let Ok(mut client) = within(wait, Client::connect(paths)).await? else {
        return Ok(Named::Later(reference));
    };
    match lookup(&mut client, &reference, cwd, fork, wait).await {
        Ok(session) => Ok(Named::Chat(Box::new(session))),
        Err(Missed::Outage(_)) => Ok(Named::Later(reference)),
        Err(Missed::Stop(error)) => Err(error),
    }
}

/// Why a lookup found no chat.
enum Missed {
    /// The daemon went away or drains to stop: look again on the daemon
    /// that answers next.
    Outage(RuntimeError),
    /// No chat matched, the daemon refused or it did not answer in time:
    /// the launch stops with this error.
    Stop(Box<dyn Error>),
}

impl From<Box<dyn Error>> for Missed {
    fn from(error: Box<dyn Error>) -> Self {
        Self::Stop(error)
    }
}

impl Missed {
    /// A failed request: an outage, or the launch's error.
    fn of(error: RuntimeError) -> Self {
        if is_outage(&error) {
            Self::Outage(error)
        } else {
            Self::Stop(failure(error))
        }
    }
}

/// Runs `step`, failing with [`TIMED_OUT`] when `wait` is given and passes
/// first.
async fn within<T>(
    wait: Option<Duration>,
    step: impl Future<Output = T>,
) -> Result<T, Box<dyn Error>> {
    match wait {
        Some(wait) => tokio::time::timeout(wait, step)
            .await
            .map_err(|_| -> Box<dyn Error> { Box::new(Failure::new(TIMED_OUT)) }),
        None => Ok(step.await),
    }
}

/// The chat `reference` names, or the reference CLI's error when none does.
/// A whole ID written in another form, such as without hyphens, is looked
/// up as written with them. The journal never names an ephemeral chat, but
/// `--session` with a whole ID attaches to one while it runs, as `quip
/// resume ID` does, of which it is the alias; `--fork` cannot copy one.
async fn lookup(
    client: &mut Client,
    reference: &str,
    cwd: &Path,
    fork: bool,
    wait: Option<Duration>,
) -> Result<Session, Missed> {
    let id = reference.parse::<SessionId>().ok();
    let canonical = id.map_or_else(|| reference.to_owned(), |id| id.to_string());
    match within(wait, session_reference::resolve(client, &canonical, cwd)).await? {
        Ok(Some(session)) => return Ok(session),
        Ok(None) => {}
        Err(error) => return Err(Missed::of(error)),
    }
    if let Some(id) = id.filter(|_| !fork)
        && let Some(chat) = within(wait, active_ephemeral(client, id))
            .await?
            .map_err(Missed::of)?
    {
        return Ok(chat);
    }
    Err(Missed::Stop(Box::new(Failure::no_session(reference))))
}

/// The ephemeral chat with this ID, while it runs.
async fn active_ephemeral(
    client: &mut Client,
    id: SessionId,
) -> quip_runtime::Result<Option<Session>> {
    match client.request(ClientAction::ListEphemeral).await? {
        ServerResult::Sessions(chats) => Ok(chats
            .into_iter()
            .find(|chat| chat.id == id && !chat.archived)),
        _ => Err(RuntimeError::State(
            "daemon returned the wrong ephemeral chats".into(),
        )),
    }
}

/// The chat to attach for `named`: with `fork`, a new chat in `cwd` that
/// copies it, otherwise the chat itself. A file is imported first, or found
/// when it was imported before: `--session` imports it where `quip session
/// import` would put it, and `--fork` into `cwd`, so a fork leaves no new
/// chat in another directory. That import stands in for the file, as the
/// file itself does for the reference CLI: `--session` opens it, and each
/// `--fork` copies it, so every fork starts from the file's history.
///
/// Without a daemon, `daemon` waits while the user service updates,
/// restarts or starts one, saying so, and a chat looked up only now is
/// looked up again on the next daemon when the one that answered goes away
/// or drains to stop. An import or a fork that a daemon refuses because it
/// drains to stop took nothing, so it is made again on the next daemon; a
/// fork whose connection dropped may have been made, so it is not. A
/// terminal launch passes `wait`, the most it waits for each request of
/// that lookup.
pub async fn open(
    paths: &RuntimePaths,
    named: Named,
    fork: bool,
    destination: Option<SessionId>,
    cwd: &Path,
    wait: Option<Duration>,
    daemon: &mut LaunchWait,
) -> Result<SessionId, Box<dyn Error>> {
    let named = match named {
        Named::Chat(session) if !fork => return Ok(session.id),
        named => named,
    };
    let mut client = daemon.connect(paths).await?;
    let (source, imported) = match named {
        Named::Chat(session) => (*session, false),
        Named::Later(reference) => loop {
            match lookup(&mut client, &reference, cwd, fork, wait).await {
                Ok(session) => break (session, false),
                Err(Missed::Outage(error)) => client = daemon.recover(paths, error).await?,
                Err(Missed::Stop(error)) => return Err(daemon.stop(error)),
            }
        },
        Named::File(path) => loop {
            match session_reference::import(&mut client, paths, &path, fork.then_some(cwd)).await {
                Ok(session) => break (session, true),
                Err(error) if is_draining(&error) => {
                    client = daemon.recover(paths, error).await?;
                }
                Err(error) => return Err(daemon.stop(failure(error))),
            }
        },
    };
    if !fork {
        daemon.done()?;
        return if imported {
            opened_import(&source)
        } else {
            Ok(source.id)
        };
    }
    let destination = destination.unwrap_or_default();
    loop {
        match session_reference::fork_to(&mut client, paths, &source, cwd, destination).await {
            Ok(copy) => {
                daemon.done()?;
                return Ok(copy.id);
            }
            Err(error) if is_draining(&error) => client = daemon.recover(paths, error).await?,
            Err(error) => return Err(daemon.stop(failure(error))),
        }
    }
}

/// The chat `--session FILE` opens: the file's import, unless that chat was
/// deleted. A repeated import finds the deleted chat rather than making a
/// new one, so the file opens again only once the chat is restored; `--fork
/// FILE` still copies it.
fn opened_import(imported: &Session) -> Result<SessionId, Box<dyn Error>> {
    if imported.archived {
        return Err(Box::new(Failure::new(format!(
            "Error: The chat this file was imported into was deleted. Restore it with quip session unarchive {}.",
            imported.id
        ))));
    }
    Ok(imported.id)
}

/// A refusal or failure while finding or opening the chat, as the reference
/// CLI reports one: `Error: <text>` in red, exit 1. The daemon's refusal
/// reads without the journal's kind prefix, as in `Error: wait for the
/// current response to finish before changing the session tree`.
fn failure(error: RuntimeError) -> Box<dyn Error> {
    let text = match &error {
        RuntimeError::Remote(error) => session_reference::refusal(error).to_owned(),
        error => error.to_string(),
    };
    Box::new(Failure::new(format!("Error: {text}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn errors(fork: Option<&str>, choices: Choices<'_>) -> Vec<String> {
        diagnostics(fork, &choices)
            .into_iter()
            .map(|diagnostic| diagnostic.to_string())
            .collect()
    }

    const NONE: Choices<'static> = Choices {
        session: None,
        session_id: None,
        continue_last: false,
        resume: false,
        ephemeral: false,
    };

    #[test]
    fn a_fork_names_each_other_choice_in_order() {
        assert!(errors(Some("3f2a"), NONE).is_empty());
        assert!(
            errors(
                None,
                Choices {
                    resume: true,
                    ..NONE
                }
            )
            .is_empty()
        );
        assert_eq!(
            errors(
                Some("3f2a"),
                Choices {
                    session: Some("b"),
                    session_id: None,
                    continue_last: true,
                    resume: true,
                    ephemeral: true,
                }
            ),
            ["Error: --fork cannot be combined with --session, --continue, --resume, --no-session"]
        );
        assert_eq!(
            errors(
                Some("3f2a"),
                Choices {
                    ephemeral: true,
                    ..NONE
                }
            ),
            ["Error: --fork cannot be combined with --no-session"]
        );
    }

    #[test]
    fn an_empty_value_names_its_flag() {
        assert_eq!(
            errors(Some(""), NONE),
            ["Error: --fork requires a session ID"]
        );
        // An empty value chooses nothing, so nothing conflicts with it.
        assert_eq!(
            errors(
                Some(""),
                Choices {
                    session: Some(""),
                    resume: true,
                    ..NONE
                }
            ),
            [
                "Error: --fork requires a session ID",
                "Error: --session requires a session ID"
            ]
        );
        assert_eq!(
            errors(
                Some("a"),
                Choices {
                    session: Some(""),
                    ..NONE
                }
            ),
            ["Error: --session requires a session ID"]
        );
    }
}
