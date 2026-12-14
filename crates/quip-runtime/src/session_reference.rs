//! The chat a command line names with `--session` or `--fork`: a chat by its
//! ID or the start of it, or a session file, which is imported first. The
//! file's import stands in for the file: `--session` opens it, and each
//! `--fork` copies it. A fork copies the chat into the current directory,
//! bound to this process's environment, as the reference CLI forks a
//! session into the directory it runs in.
//!
//! Print mode and the terminal share these steps; the CLI words their
//! failures.

use crate::{
    Client, EnvironmentStore, Result, RuntimeError, RuntimePaths,
    interchange_client::{
        EnvView, ForeignImportError, ForeignImportOptions, ForeignImportSnapshot, ForeignSource,
        prepare_foreign_import, sniff_transcript, stage_foreign_import,
    },
    transfer_client::{import_session, normalize_path},
    turn::request,
};
use quip_types::*;
use std::path::{Path, PathBuf};

/// What a `--session` or `--fork` value names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reference {
    /// A session file: a Quip export, a session of the reference CLI, a
    /// Claude Code session or a Codex rollout.
    File(PathBuf),
    /// A chat by its whole ID or the start of it.
    Chat(String),
}

impl Reference {
    /// The reference CLI's rule: a value that contains `/` or `\`, or ends
    /// with `.jsonl`, is a file, and any other value is a chat ID or the
    /// start of one. A compressed Codex rollout, ending with `.jsonl.zst`,
    /// is a file too. `~` and `file://` expand as they do for `--export`,
    /// and a relative path is taken from `cwd`.
    pub fn parse(value: &str, cwd: &Path) -> Self {
        if value.contains('/')
            || value.contains('\\')
            || value.ends_with(".jsonl")
            || value.ends_with(".jsonl.zst")
        {
            Self::File(cwd.join(normalize_path(value)))
        } else {
            Self::Chat(value.to_owned())
        }
    }
}

/// The persistent chat `reference` names in a client working in `cwd`: the
/// chat with that ID, deleted or not, else the most recently updated chat
/// that is not deleted and whose ID starts with it, a root chat before a
/// sub-agent's, then one stored in `cwd`. `None` when no chat matches. An ephemeral chat is never found.
pub async fn resolve(client: &mut Client, reference: &str, cwd: &Path) -> Result<Option<Session>> {
    let action = ClientAction::ResolveSession {
        reference: reference.to_owned(),
        cwd: cwd.to_string_lossy().into_owned(),
    };
    match request(client, action).await? {
        ServerResult::SessionMatch(found) => Ok(found),
        _ => Err(state("daemon returned the wrong session match")),
    }
}

/// Imports the session file at `path`, or finds the chat an import of the
/// same file made earlier. A Claude Code session or a Codex rollout is
/// imported as `quip session import` imports one, with its history fitted to
/// the chat's context, but without asking first, since the command line
/// named the file; any other file is read as a Quip export or a session of
/// the reference CLI. A new chat runs in `cwd`, or without it where `quip
/// session import` would put it, and is bound to this process's
/// environment.
pub async fn import(
    client: &mut Client,
    paths: &RuntimePaths,
    path: &Path,
    cwd: Option<&Path>,
) -> Result<Session> {
    // A file that cannot be read is left to the importer, which names it.
    let agent = std::fs::canonicalize(path)
        .ok()
        .and_then(|canonical| Some((sniff_transcript(&canonical).ok()??, canonical)));
    let Some((agent, canonical)) = agent else {
        return Ok(import_session(client, paths, path, cwd).await?.session);
    };
    let options = ForeignImportOptions {
        agent,
        source: ForeignSource::Path(canonical),
        cwd: cwd.map(Path::to_owned),
        use_recorded_cwd: false,
        fit: FitMode::Auto,
        policy: FitPolicy::default(),
    };
    let here = std::env::current_dir()?;
    let env = EnvView::from_vars(std::env::vars_os());
    let upload = tokio::task::spawn_blocking(move || prepare_foreign_import(&env, &options, &here))
        .await
        .map_err(|_| RuntimeError::WorkerStopped)?
        .map_err(foreign)?;
    // The snapshot is captured first so that its values are redacted from
    // the converted history.
    let snapshot = ForeignImportSnapshot::capture(paths)?;
    let preview = stage_foreign_import(client, &upload, Some(snapshot.id()))
        .await
        .map_err(foreign)?;
    Ok(snapshot
        .commit(client, &preview)
        .await
        .map_err(foreign)?
        .session)
}

/// Copies the active path of `source` into a new chat in `cwd`, bound to a
/// new snapshot of this process's environment, and returns the copy. It
/// keeps the source's name, model choices and tool selection. A deleted
/// source is copied too. A source changed meanwhile is read again once. A
/// source with nothing to copy gives a new empty chat with the same choices.
/// Older daemons only preserve the name and tool selection. The daemon's
/// refusal, such as for a source that is still answering, comes back as
/// [`RuntimeError::Remote`], and the snapshot is removed unless the copy may
/// exist after all; a daemon that drains to stop made none.
pub async fn fork(
    client: &mut Client,
    paths: &RuntimePaths,
    source: &Session,
    cwd: &Path,
) -> Result<Session> {
    fork_to(client, paths, source, cwd, SessionId::new()).await
}

/// Like a normal fork, with an ID selected by the caller. Both an empty
/// source and a revision retry use that same destination.
pub async fn fork_to(
    client: &mut Client,
    paths: &RuntimePaths,
    source: &Session,
    cwd: &Path,
    destination: SessionId,
) -> Result<Session> {
    let cwd = std::fs::canonicalize(cwd)?;
    let cwd = cwd
        .to_str()
        .ok_or_else(|| state("the working directory must be UTF-8"))?
        .to_owned();
    let snapshots = EnvironmentStore::open(&paths.state)?;
    let snapshot = snapshots.capture_current()?;
    let result = copy(client, source.clone(), cwd, snapshot, destination).await;
    // A daemon that drains to stop refuses as busy, but took nothing.
    if let Err(RuntimeError::Remote(error)) = &result
        && (!matches!(error.code, ErrorCode::Busy | ErrorCode::Internal)
            || quip_types::is_shutdown_refusal(error))
    {
        let _ = snapshots.discard(snapshot);
    }
    result
}

async fn copy(
    client: &mut Client,
    mut source: Session,
    cwd: String,
    snapshot: EnvironmentId,
    destination: SessionId,
) -> Result<Session> {
    let mut retried = false;
    loop {
        let branch = match request(
            client,
            ClientAction::GetBranch {
                branch_id: source.active_branch,
            },
        )
        .await?
        {
            ServerResult::Branch(branch) => branch,
            _ => return Err(state("daemon returned the wrong branch")),
        };
        let fork = Command::ForkSession {
            source_session_id: source.id,
            expected_revision: source.metadata_revision,
            expected_context_revision: branch.context_revision,
            target: SessionForkTarget::ActiveLeaf,
            id: destination,
            branch_id: BranchId::new(),
            cwd: Some(cwd.clone()),
            environment: Some(snapshot),
        };
        match execute(client, fork).await {
            Err(RuntimeError::Remote(error))
                if !retried
                    && error.code == ErrorCode::Conflict
                    && refusal(&error).starts_with("expected revision ") =>
            {
                retried = true;
                source = match request(
                    client,
                    ClientAction::GetSession {
                        session_id: source.id,
                    },
                )
                .await?
                {
                    ServerResult::Session(session) => session,
                    _ => return Err(state("daemon returned the wrong session")),
                };
            }
            Err(RuntimeError::Remote(error))
                if error.code == ErrorCode::InvalidRequest
                    && refusal(&error) == "nothing to clone yet" =>
            {
                return empty_copy(client, &source, cwd, snapshot, destination).await;
            }
            result => return result,
        }
    }
}

/// Compatibility with daemons that refused to fork an empty chat. A new
/// daemon copies its model and tool choices in the fork transaction.
async fn empty_copy(
    client: &mut Client,
    source: &Session,
    cwd: String,
    snapshot: EnvironmentId,
    destination: SessionId,
) -> Result<Session> {
    let tools = match request(
        client,
        ClientAction::GetChatTools {
            session_id: source.id,
        },
    )
    .await?
    {
        ServerResult::ChatTools(state) if state.session_id == source.id => {
            Some(state.record.flags).filter(|flags| !flags.is_default())
        }
        _ => return Err(state("daemon returned the wrong tool selection")),
    };
    execute(
        client,
        Command::CreateSession {
            id: destination,
            branch_id: BranchId::new(),
            parent_id: None,
            cwd,
            name: source.name.clone(),
            environment: Some(snapshot),
            tools,
        },
    )
    .await
}

/// Runs a command that answers with a chat.
async fn execute(client: &mut Client, command: Command) -> Result<Session> {
    let action = ClientAction::Execute(Box::new(CommandRequest::new(command)));
    match request(client, action).await? {
        ServerResult::Command(outcome) => match outcome.result {
            CommandResult::Session(session) => Ok(session),
            _ => Err(state("daemon returned the wrong chat")),
        },
        _ => Err(state("daemon returned the wrong receipt")),
    }
}

/// The daemon's reason for a refusal, without the journal's kind prefix,
/// as in `wait for the current response to finish before changing the
/// session tree`.
pub fn refusal(error: &ProtocolError) -> &str {
    let message = error.message.trim();
    ["busy: ", "conflict: ", "invalid operation: "]
        .iter()
        .find_map(|prefix| message.strip_prefix(prefix))
        .unwrap_or(message)
}

fn foreign(error: ForeignImportError) -> RuntimeError {
    match error {
        ForeignImportError::Runtime(error) => error,
        error => RuntimeError::State(error.to_string()),
    }
}

fn state(message: &str) -> RuntimeError {
    RuntimeError::State(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_with_a_separator_or_a_session_file_name_is_a_file() {
        let cwd = Path::new("/work");
        for (value, path) in [
            ("./chat.jsonl", "/work/./chat.jsonl"),
            ("chat.jsonl", "/work/chat.jsonl"),
            ("rollout.jsonl.zst", "/work/rollout.jsonl.zst"),
            ("/tmp/chat.json", "/tmp/chat.json"),
            ("exports\\chat", "/work/exports\\chat"),
            ("file:///tmp/a%20b.jsonl", "/tmp/a b.jsonl"),
        ] {
            assert_eq!(
                Reference::parse(value, cwd),
                Reference::File(PathBuf::from(path)),
                "{value}"
            );
        }
        for value in ["3f2a", "3F2A-91", "chat.json", "~", ""] {
            assert_eq!(
                Reference::parse(value, cwd),
                Reference::Chat(value.into()),
                "{value}"
            );
        }
        let home = std::env::home_dir().unwrap();
        assert_eq!(
            Reference::parse("~/chat.jsonl", cwd),
            Reference::File(home.join("chat.jsonl"))
        );
    }

    #[test]
    fn a_refusal_reads_without_the_journal_prefix() {
        for (message, reason) in [
            (
                "conflict: wait for the current response to finish before changing the session tree",
                "wait for the current response to finish before changing the session tree",
            ),
            (
                "invalid operation: nothing to clone yet",
                "nothing to clone yet",
            ),
            ("session 3f2a was not found", "session 3f2a was not found"),
        ] {
            assert_eq!(
                refusal(&ProtocolError::new(ErrorCode::Conflict, message)),
                reason
            );
        }
    }
}
