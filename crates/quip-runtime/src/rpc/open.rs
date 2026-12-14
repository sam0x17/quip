//! Opening a chat on a control connection: at startup, and when a command
//! binds another chat. A new chat is created, a saved one is bound, the
//! process's model flags are applied, and the chat's journal head becomes
//! the event stream's cursor.

use super::{daemon_error, pool::Binding, unexpected};
use crate::{
    Client, EnvironmentStore, RuntimePaths, SessionCreation,
    chat_setup::{self, ChatOrigin, PreparedSetup},
    turn,
};
use quip_types::{
    ClientAction, CommandResult, EventSequence, ServerResult, Session, SessionId,
    rpc::{RpcError, RpcErrorCode},
};
use std::path::{Path, PathBuf};

/// The chat [`open`] binds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// A new chat working in `cwd`. An ephemeral one lasts while a
    /// connection holds it.
    New { ephemeral: bool, cwd: PathBuf },
    /// A saved chat by ID.
    Existing(SessionId),
    /// The most recently updated saved chat in `cwd`, or a new saved chat
    /// there when it has none.
    Continue { cwd: PathBuf },
}

/// A chat [`open`] bound.
pub(crate) struct Opened {
    pub session: Session,
    pub binding: Binding,
}

/// Opens `target` on `control`, a connection to the daemon with process ID
/// `daemon_pid`, as the process's `generation`th binding. The setup's tool
/// and model flags apply to the chat, and its name only when `first`: a chat
/// this call creates gets the name in the command that creates it, and an
/// existing one by a rename. Their warnings go to stderr, since stdout
/// carries only the protocol.
pub(crate) async fn open(
    control: &mut Client,
    paths: &RuntimePaths,
    target: Target,
    setup: &PreparedSetup,
    first: bool,
    daemon_pid: u32,
    generation: u64,
) -> Result<Opened, RpcError> {
    // Whether this process created the chat, with the setup's tools.
    let (session, open, created_here) = match target {
        Target::New { ephemeral, cwd } => {
            let (session, open) = create(control, paths, ephemeral, &cwd, setup, first).await?;
            (session, open, true)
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
            (session, None, false)
        }
        // Continuing where there is no saved chat starts a new saved one
        // there, as upstream's `--continue` does.
        Target::Continue { cwd } => match turn::newest_chat(control, &cwd)
            .await
            .map_err(daemon_error)?
        {
            Some(session) => (session, None, false),
            None => {
                let (session, open) = create(control, paths, false, &cwd, setup, first).await?;
                (session, open, true)
            }
        },
    };
    let session = if created_here {
        session
    } else {
        turn::check_directory(control, session)
            .await
            .map_err(daemon_error)?
    };
    let session_id = session.id;
    let origin = if created_here {
        ChatOrigin::Created
    } else {
        ChatOrigin::Existing
    };
    let mut warnings = Vec::new();
    // A chat this call created has the name already, and naming it again
    // could undo a rename another client made since.
    let apply_name = first && !created_here;
    let applied = chat_setup::apply(
        control,
        session_id,
        setup,
        apply_name,
        origin,
        &mut warnings,
    )
    .await;
    for warning in warnings {
        eprintln!("{warning}");
    }
    applied.map_err(daemon_error)?;
    if setup.approve.is_none()
        && let Some(notice) = chat_setup::read_trust_notice(control, session_id)
            .await
            .map_err(daemon_error)?
    {
        eprintln!("{notice}");
    }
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

/// Creates a chat working in `cwd`, named by the setup when `first`, and
/// returns it with, for an ephemeral one, the command that created it and
/// the chat as created.
async fn create(
    control: &mut Client,
    paths: &RuntimePaths,
    ephemeral: bool,
    cwd: &Path,
    setup: &PreparedSetup,
    first: bool,
) -> Result<(Session, Option<(ClientAction, Session)>), RpcError> {
    let open = EnvironmentStore::create_session_with(
        &paths.state,
        cwd,
        ephemeral,
        SessionCreation {
            id: setup.initial_id.filter(|_| first),
            name: if first {
                setup.name.clone().unwrap_or_default()
            } else {
                String::new()
            },
            tools: setup.tools.clone(),
        },
    )
    .map_err(|error| RpcError::new(RpcErrorCode::Internal, error.to_string()))?;
    let response = control.request(open.clone()).await;
    if let Err(crate::RuntimeError::Remote(error)) = &response {
        EnvironmentStore::discard_refused_creation(&paths.state, &open, error);
    }
    let ServerResult::Command(outcome) = response.map_err(daemon_error)? else {
        return Err(unexpected("chat creation"));
    };
    let CommandResult::Session(session) = outcome.result else {
        return Err(unexpected("chat creation"));
    };
    let created = session.clone();
    Ok((session, ephemeral.then_some((open, created))))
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
