//! Opening a chat on a control connection: at startup, and when a command
//! binds another chat. A new chat is created, a saved one is bound, the
//! process's model flags are applied, and the chat's journal head becomes
//! the event stream's cursor.

use super::{daemon_error, pool::Binding, unexpected};
use crate::{
    Client, EnvironmentStore, RuntimePaths, SessionCreation,
    chat_setup::{self, PreparedSetup},
    turn,
};
use quip_types::{
    ClientAction, CommandResult, EventSequence, ServerResult, Session, SessionId,
    rpc::{RpcError, RpcErrorCode},
};
use std::path::PathBuf;

/// The chat [`open`] binds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// A new chat working in `cwd`. An ephemeral one lasts while a
    /// connection holds it.
    New { ephemeral: bool, cwd: PathBuf },
    /// A saved chat by ID.
    Existing(SessionId),
    /// The most recently updated saved chat in `cwd`.
    Continue { cwd: PathBuf },
}

/// A chat [`open`] bound.
pub(crate) struct Opened {
    pub session: Session,
    pub binding: Binding,
}

/// Opens `target` on `control`, a connection to the daemon with process ID
/// `daemon_pid`, as the process's `generation`th binding. The setup's model
/// flags apply to the chat, and its name only when `first`.
pub(crate) async fn open(
    control: &mut Client,
    paths: &RuntimePaths,
    target: Target,
    setup: &PreparedSetup,
    first: bool,
    daemon_pid: u32,
    generation: u64,
) -> Result<Opened, RpcError> {
    let (session, open) = match target {
        Target::New { ephemeral, cwd } => {
            let open = EnvironmentStore::create_session_with(
                &paths.state,
                &cwd,
                ephemeral,
                SessionCreation {
                    id: None,
                    name: if first {
                        setup.name.clone().unwrap_or_default()
                    } else {
                        String::new()
                    },
                },
            )
            .map_err(|error| RpcError::new(RpcErrorCode::Internal, error.to_string()))?;
            let ServerResult::Command(outcome) =
                control.request(open.clone()).await.map_err(daemon_error)?
            else {
                return Err(unexpected("chat creation"));
            };
            let CommandResult::Session(session) = outcome.result else {
                return Err(unexpected("chat creation"));
            };
            let created = session.clone();
            (session, ephemeral.then_some((open, created)))
        }
        Target::Existing(session_id) => {
            let (session, ephemeral) = turn::bind_session(control, session_id)
                .await
                .map_err(daemon_error)?;
            if ephemeral {
                return Err(RpcError::new(
                    RpcErrorCode::Unsupported,
                    format!(
                        "chat {session_id} is another process's ephemeral chat, which only that process can use"
                    ),
                ));
            }
            (session, None)
        }
        // Continuing where there is no chat fails, as print mode's
        // `--continue` does, rather than starting a new one as the reference
        // agent's does. Which of the two the RPC follows is the owner's
        // decision, still open.
        Target::Continue { cwd } => {
            let session = turn::newest_chat(control, &cwd)
                .await
                .map_err(daemon_error)?
                .ok_or_else(|| {
                    RpcError::new(
                        RpcErrorCode::NotFound,
                        "no previous chat exists for this working directory",
                    )
                })?;
            (session, None)
        }
    };
    let session_id = session.id;
    chat_setup::apply(control, session_id, setup, first)
        .await
        .map_err(daemon_error)?;
    let ServerResult::Session(session) = control
        .request(ClientAction::GetSession { session_id })
        .await
        .map_err(daemon_error)?
    else {
        return Err(unexpected("chat"));
    };
    let cursor = session_head(control, session_id).await?;
    let binding = match open {
        Some((open, created)) => Binding::ephemeral(&created, open, daemon_pid, cursor),
        None => Binding::saved(session_id, daemon_pid, cursor),
    };
    Ok(Opened {
        session,
        binding: binding.at_generation(generation),
    })
}

/// The chat's journal head.
pub(crate) async fn session_head(
    client: &mut Client,
    session_id: SessionId,
) -> Result<EventSequence, RpcError> {
    let heads = ClientAction::WaitEvents {
        session_id,
        after: 0,
        limit: 0,
        preview: None,
        wait_ms: 0,
    };
    match client.request(heads).await.map_err(daemon_error)? {
        ServerResult::EventWait(wait) => Ok(wait.session_head),
        _ => Err(super::incompatible()),
    }
}
