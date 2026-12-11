//! The commands that bind another chat (`new_session`, `switch_session`,
//! `fork`, `clone`), rename the bound chat or delete it. They run in the
//! mutation lane, one at a time in the order they were read.
//!
//! Binding another chat opens a new control connection first, so a daemon at
//! its connection limit fails the command before anything changes. The chat
//! is opened on it as at startup and gets the process's model flags; then
//! the event stream and every command read after it use the new chat.
//! Commands already running finish on the chat and connections they took,
//! and the last chat's connections close once they finish, which ends an
//! ephemeral chat nothing else holds.

use super::{
    Answer, Data, Expected, Receipt, fields,
    read::{stored_text, text_of},
    transfers,
};
use crate::{
    Client,
    rpc::{
        Shared, daemon_error,
        open::{self, Target},
        output::Mark,
        pool::{self, Lease, Pool},
        requests::Ticket,
        unexpected,
    },
    transfer_client,
};
use quip_types::{
    BranchId, ClientAction, Command, CommandOutcome, CommandRequest, CommandResult, Message,
    NodeId, NodePayload, Role, ServerResult, SessionForkTarget, SessionId,
    rpc::{RpcError, RpcErrorCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) fn unsupported(message: impl Into<String>) -> RpcError {
    RpcError::new(RpcErrorCode::Unsupported, message)
}

/// Refuses a command that needs a saved chat when the bound one is
/// ephemeral.
fn saved_only(pool: &Pool, what: &str) -> Result<(), RpcError> {
    pool.binding.check()?;
    if pool.binding.ephemeral_chat() {
        return Err(unsupported(format!(
            "An ephemeral chat cannot be {what}; the daemon does that for saved chats only"
        )));
    }
    Ok(())
}

/// The answer `BindSession` gives for a deleted chat: for an ephemeral one,
/// as the connection holding it gets it, without the restore hint.
fn deleted(session_id: SessionId, ephemeral: bool) -> RpcError {
    RpcError::new(
        RpcErrorCode::NotFound,
        if ephemeral {
            "This chat was deleted.".to_owned()
        } else {
            format!("This chat was deleted. Restore it with quip session unarchive {session_id}.")
        },
    )
}

/// A control connection for the next chat, opened before anything changes.
async fn connect(shared: &Shared) -> Result<(Client, u32), RpcError> {
    pool::handshake(&shared.context.paths, shared.tuning.handshake).await
}

/// Opens `target` on `control`, a connection to the daemon with process ID
/// `daemon_pid`, and binds it. The answer is written after `session_bound`.
async fn bind(
    shared: &Shared,
    mut control: Client,
    daemon_pid: u32,
    target: Target,
    mut data: serde_json::Map<String, Value>,
) -> Result<Answer, RpcError> {
    let generation = shared.next_generation();
    let opened = tokio::time::timeout(
        shared.tuning.request,
        open::open(
            &mut control,
            &shared.context.paths,
            target,
            &shared.context.setup,
            false,
            daemon_pid,
            generation,
        ),
    )
    .await
    .map_err(|_| {
        RpcError::new(
            RpcErrorCode::DaemonTimeout,
            "the quip daemon did not answer in time while the chat was opened",
        )
    })??;
    let session_id = opened.session.id;
    let cursor = opened.binding.cursor();
    shared.bind(control, opened).await?;
    data.insert("cancelled".into(), false.into());
    data.insert("sessionId".into(), session_id.to_string().into());
    Ok(Answer {
        data: Data::Value(data.into()),
        receipt: None,
        through: Some(Mark::new(generation, cursor)),
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewSession {
    parent_session: Option<Value>,
}

/// `new_session`: creates a chat in the process's working directory, an
/// ephemeral one when the process started with one, and binds it.
pub(super) async fn new_session(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    record: Value,
) -> Result<Answer, RpcError> {
    let NewSession { parent_session } = fields("new_session", record)?;
    if parent_session.is_some_and(|parent| !parent.is_null()) {
        return Err(unsupported(
            "parentSession is not supported: a Quip chat's parent is the chat that delegated work to it",
        ));
    }
    let (control, daemon_pid) = connect(shared).await?;
    ticket.submit()?;
    let target = Target::New {
        ephemeral: shared.context.ephemeral,
        cwd: shared.context.cwd.clone(),
    };
    bind(shared, control, daemon_pid, target, serde_json::Map::new()).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwitchSession {
    session_path: Option<String>,
    session_id: Option<String>,
}

/// `switch_session`: a chat ID binds that chat; any other `sessionPath` is a
/// file, imported first. Importing the same file again finds the chat the
/// first import created.
pub(super) async fn switch_session(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    record: Value,
) -> Result<Answer, RpcError> {
    let SwitchSession {
        session_path,
        session_id,
    } = fields("switch_session", record)?;
    let chosen = match (session_id, session_path) {
        (Some(id), _) => Some(id.parse::<SessionId>().map_err(|_| {
            RpcError::invalid_request(format!("sessionId {id:?} is not a chat ID"))
        })?),
        (None, Some(path)) if path.trim().is_empty() => {
            return Err(RpcError::invalid_request("sessionPath cannot be empty"));
        }
        (None, Some(path)) => match path.parse::<SessionId>() {
            Ok(id) => Some(id),
            Err(_) => {
                let file = shared
                    .context
                    .cwd
                    .join(transfer_client::normalize_path(&path));
                let (mut control, daemon_pid) = connect(shared).await?;
                let (id, applied) = transfers::import(shared, ticket, &mut control, &file).await?;
                let mut data = serde_json::Map::new();
                data.insert("imported".into(), applied.into());
                return bind(shared, control, daemon_pid, Target::Existing(id), data).await;
            }
        },
        (None, None) => None,
    };
    let Some(id) = chosen else {
        return Err(RpcError::invalid_request(
            "switch_session needs sessionPath or sessionId",
        ));
    };
    let mut data = serde_json::Map::new();
    data.insert("imported".into(), false.into());
    let pool = shared.pool();
    if pool.binding.session_id == id && pool.binding.check().is_ok() {
        // The chat is bound already; nothing changes. A deleted one is
        // refused as binding it again would be.
        let mut lease = pool.general().await?;
        let ServerResult::Session(session) = lease
            .request(ClientAction::GetSession { session_id: id })
            .await?
        else {
            return Err(unexpected("chat"));
        };
        drop(lease);
        if session.archived {
            return Err(deleted(id, pool.binding.ephemeral_chat()));
        }
        data.insert("cancelled".into(), false.into());
        data.insert("sessionId".into(), id.to_string().into());
        return Ok(Data::Value(data.into()).into());
    }
    drop(pool);
    let (control, daemon_pid) = connect(shared).await?;
    ticket.submit()?;
    bind(shared, control, daemon_pid, Target::Existing(id), data).await
}

/// Copies the bound chat with `ForkSession`, sending the command on
/// `control`, the new chat's connection. The chat's revisions are read just
/// before, and once more when another client changed it in between.
async fn copy(
    control: &mut Client,
    source: &Arc<Pool>,
    ticket: &Ticket,
    target: SessionForkTarget,
) -> Result<SessionId, RpcError> {
    let session_id = source.binding.session_id;
    for attempt in 0.. {
        let mut lease = source.general().await?;
        let (session, branch) = crate::rpc::hydrate::chat(&mut lease, session_id).await?;
        drop(lease);
        let copy = SessionId::new();
        let command = CommandRequest::new(Command::ForkSession {
            source_session_id: session_id,
            expected_revision: session.metadata_revision,
            expected_context_revision: branch.context_revision,
            target,
            id: copy,
            branch_id: BranchId::new(),
            // The copy keeps the source's directory and environment.
            cwd: None,
            environment: None,
        });
        if attempt == 0 {
            ticket.submit()?;
        }
        match execute(control, command).await {
            Ok(_) => return Ok(copy),
            Err(error) if Expected::Current.retries(&error, attempt) => {}
            Err(error) => return Err(error),
        }
    }
    unreachable!("the second conflict is returned")
}

/// Sends a durable command on a connection of its own.
async fn execute(client: &mut Client, command: CommandRequest) -> Result<CommandOutcome, RpcError> {
    match client
        .request(ClientAction::Execute(Box::new(command)))
        .await
        .map_err(daemon_error)?
    {
        ServerResult::Command(outcome) => Ok(*outcome),
        _ => Err(unexpected("command")),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fork {
    entry_id: String,
}

/// The text of a user message in the bound chat, which a fork starts
/// before, or `Invalid entry ID for forking` for any other entry.
async fn prompt_text(
    lease: &mut Lease,
    session_id: SessionId,
    entry: &str,
) -> Result<String, RpcError> {
    let invalid = || RpcError::invalid_request("Invalid entry ID for forking");
    let node_id = entry.parse::<NodeId>().map_err(|_| invalid())?;
    let node = match lease
        .request(ClientAction::GetSessionNode {
            session_id,
            node_id,
        })
        .await
    {
        Ok(ServerResult::SessionNode(node)) => node,
        Ok(_) => return Err(unexpected("node")),
        Err(error) if error.code == RpcErrorCode::NotFound => return Err(invalid()),
        Err(error) => return Err(error),
    };
    let NodePayload::Message(Message {
        role: Role::User,
        content,
        ..
    }) = node.payload
    else {
        return Err(invalid());
    };
    let hint = "read it with get_entries and blobs \"ref\"";
    let bodies = stored_text(lease, &[&content], "The prompt's text", hint).await?;
    Ok(text_of(&content, &bodies))
}

/// `fork`: a new chat with the history before a user message, bound, and
/// that message's text for the host's editor.
pub(super) async fn fork(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    record: Value,
) -> Result<Answer, RpcError> {
    let Fork { entry_id } = fields("fork", record)?;
    let source = shared.pool();
    saved_only(&source, "forked")?;
    let mut lease = source.general().await?;
    let text = prompt_text(&mut lease, source.binding.session_id, &entry_id).await?;
    drop(lease);
    let node = entry_id.parse::<NodeId>().expect("checked by prompt_text");
    let (mut control, daemon_pid) = connect(shared).await?;
    let copy = copy(
        &mut control,
        &source,
        ticket,
        SessionForkTarget::BeforeUser(node),
    )
    .await?;
    drop(source);
    let mut data = serde_json::Map::new();
    data.insert("text".into(), text.into());
    bind(shared, control, daemon_pid, Target::Existing(copy), data).await
}

/// `clone`: a new chat with the bound chat's active path, bound.
pub(super) async fn clone(shared: &Arc<Shared>, ticket: &Ticket) -> Result<Answer, RpcError> {
    let source = shared.pool();
    saved_only(&source, "cloned")?;
    let mut lease = source.general().await?;
    let (_, branch) = crate::rpc::hydrate::chat(&mut lease, source.binding.session_id).await?;
    drop(lease);
    if branch.head.is_none() {
        return Err(RpcError::invalid_request(
            "Cannot clone session: no current entry selected",
        ));
    }
    let (mut control, daemon_pid) = connect(shared).await?;
    let copy = copy(&mut control, &source, ticket, SessionForkTarget::ActiveLeaf).await?;
    drop(source);
    bind(
        shared,
        control,
        daemon_pid,
        Target::Existing(copy),
        serde_json::Map::new(),
    )
    .await
}

/// Sends a command built from the bound chat's metadata revision on a
/// general connection, with the revision rule of [`Expected`]. The answer
/// carries the receipt and follows the command's event records.
async fn change_chat(
    pool: &Arc<Pool>,
    ticket: &Ticket,
    expected: Expected,
    command: impl Fn(SessionId, quip_types::Revision) -> Command,
) -> Result<Answer, RpcError> {
    pool.binding.check()?;
    let session_id = pool.binding.session_id;
    let mut lease = pool.general().await?;
    for attempt in 0.. {
        let ServerResult::Session(session) = lease
            .request(ClientAction::GetSession { session_id })
            .await?
        else {
            return Err(unexpected("chat"));
        };
        let request = CommandRequest::new(command(
            session_id,
            expected.revision(session.metadata_revision),
        ));
        if attempt == 0 {
            ticket.submit()?;
        }
        match lease
            .request(ClientAction::Execute(Box::new(request)))
            .await
        {
            Ok(ServerResult::Command(outcome)) => {
                let CommandResult::Session(_) = outcome.result else {
                    return Err(unexpected("chat"));
                };
                return Ok(Answer {
                    data: Data::Value(json!({})),
                    receipt: Some(Receipt::of(&outcome)),
                    through: Some(Mark::new(pool.binding.generation, outcome.last_event)),
                });
            }
            Ok(_) => return Err(unexpected("command")),
            Err(error) if expected.retries(&error, attempt) => {}
            Err(error) => return Err(error),
        }
    }
    unreachable!("the second conflict is returned")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetSessionName {
    name: String,
    expected_revision: Option<quip_types::Revision>,
}

/// `set_session_name`: renames the bound chat to the trimmed name.
pub(super) async fn set_session_name(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    record: Value,
) -> Result<Answer, RpcError> {
    let SetSessionName {
        name,
        expected_revision,
    } = fields("set_session_name", record)?;
    let name = name.trim();
    if name.is_empty() {
        return Err(RpcError::invalid_request("Session name cannot be empty"));
    }
    let pool = shared.pool();
    change_chat(
        &pool,
        ticket,
        Expected::new(expected_revision),
        |session_id, expected_revision| Command::RenameSession {
            session_id,
            expected_revision,
            name: name.to_owned(),
        },
    )
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteSession {
    expected_revision: Option<quip_types::Revision>,
}

/// `delete_session`: archives the bound chat, which stays bound for reads.
pub(super) async fn delete_session(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    record: Value,
) -> Result<Answer, RpcError> {
    let DeleteSession { expected_revision } = fields("delete_session", record)?;
    let pool = shared.pool();
    change_chat(
        &pool,
        ticket,
        Expected::new(expected_revision),
        |session_id, expected_revision| Command::ArchiveSession {
            session_id,
            expected_revision,
        },
    )
    .await
}
