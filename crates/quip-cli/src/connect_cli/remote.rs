//! Runs only on the remote host before attaching a terminal. The remote
//! daemon resolves the session and owns both working directory and tools.
use super::{Endpoint, HANDSHAKE_BYTES, RECORD, Result, Selection, socket_name};
use quip_runtime::daemon_state::{DaemonTransition, daemon_transition, is_daemon_absent};
use quip_runtime::{Client, EnvironmentStore, RuntimeError, RuntimePaths, SessionCreation};
use quip_types::{
    ClientAction, CommandResult, PROTOCOL_VERSION, ServerResult, Session, SessionCursor, SessionId,
};
use std::{io::Read, path::Path};

// Settings alone allow a larger packet for the system prompt. A distinct
// prefix keeps malformed requests and older hosts out of chat selection.
pub(super) fn read_packet(mut reader: impl Read) -> Result<Vec<u8>> {
    let mut input = Vec::new();
    let marker = super::settings::RECORD.as_bytes();
    reader
        .by_ref()
        .take(marker.len() as u64)
        .read_to_end(&mut input)?;
    let limit = if input == marker {
        super::settings::MAX_PACKET
    } else {
        HANDSHAKE_BYTES
    };
    reader
        .take((limit + 1 - input.len()) as u64)
        .read_to_end(&mut input)?;
    if input.len() > limit {
        return Err("SSH request exceeds the input limit".into());
    }
    Ok(input)
}

pub(crate) async fn endpoint(paths: &RuntimePaths) -> Result<()> {
    let input = read_packet(std::io::stdin().lock())?;
    if let Some(body) = input.strip_prefix(super::settings::RECORD.as_bytes()) {
        let packet = serde_json::from_slice(body)?;
        return super::settings::serve(paths, packet).await;
    }
    if let Ok(packet) = serde_json::from_slice::<super::allocation::Packet>(&input) {
        return super::allocation::serve(paths, packet).await;
    }
    if let Ok(packet) = serde_json::from_slice::<super::automatic::Packet>(&input) {
        return super::automatic::serve(paths, packet);
    }
    if let Ok(packet) = serde_json::from_slice::<super::manual::Packet>(&input) {
        return super::manual::serve(paths, packet).await;
    }
    if let Ok(probe) = serde_json::from_slice::<super::compatibility::Probe>(&input) {
        return super::compatibility::serve(paths, probe).await;
    }
    let selection = if let Ok(open) = serde_json::from_slice::<super::compatibility::Open>(&input) {
        open.selection(paths)?
    } else {
        serde_json::from_slice::<Selection>(&input)?
    };
    selection.validate()?;
    let socket = paths.socket();
    socket_name(&socket)?;
    let mut client = Client::connect(paths)
        .await
        .map_err(|error| connection_error(paths, &error))?;
    let session = resolve(&mut client, paths, selection).await?;
    super::automatic::check(paths);
    let endpoint = Endpoint {
        version: PROTOCOL_VERSION,
        socket,
        session,
        check_after: None,
    };
    println!("{RECORD}{}", serde_json::to_string(&endpoint)?);
    Ok(())
}

pub(super) fn connection_error(paths: &RuntimePaths, error: &RuntimeError) -> String {
    if !is_daemon_absent(error) {
        return format!("Check that Quip is running on the remote host. {error}");
    }
    // Only the remote end can distinguish an interrupted update from a
    // stopped service. Opening a chat never changes the service policy.
    let advice = match daemon_transition(paths) {
        DaemonTransition::Updating { .. } if cfg!(target_os = "linux") => {
            "An update is pending. If an ordinary update left the daemon stopped at `committing_stop` after a reboot, run `quip daemon start`."
        }
        DaemonTransition::Updating { .. } => {
            "An update is pending. If an ordinary update was interrupted, resume it with `quip update --wait`."
        }
        DaemonTransition::AwaitingActivation => {
            "The update needs the original operator to finish activation with `--activate-drained`."
        }
        DaemonTransition::Starting | DaemonTransition::Restarting => {
            "The daemon may still be starting. Retry once it is running."
        }
        DaemonTransition::Stopped | DaemonTransition::NoService => {
            "If the service is installed and stopped, run `quip daemon start` and reconnect."
        }
    };
    format!(
        "The remote Quip daemon is unavailable. Run `quip daemon status` on the remote host. {advice}"
    )
}

pub(super) async fn resolve(
    client: &mut Client,
    paths: &RuntimePaths,
    selection: Selection,
) -> Result<Option<SessionId>> {
    let directory = selection
        .dir
        .as_deref()
        .map(quip_runtime::normalize_path)
        .map(std::fs::canonicalize)
        .transpose()?;
    if directory.as_deref().is_some_and(|path| !path.is_dir()) {
        return Err("the selected remote path is not a directory".into());
    }
    if !selection.new {
        if let Some(chat) = selection.chat.as_deref() {
            return find(client, chat, directory.as_deref()).await.map(Some);
        }
        let Some(cwd) = directory.as_deref() else {
            // The picker is remote too. Check the protocol before the
            // local terminal enters raw mode.
            client.request(ClientAction::GetDisplayProfile).await?;
            return Ok(None);
        };
        let cwd = cwd
            .to_str()
            .ok_or("the remote directory must be UTF-8")?
            .to_owned();
        match client
            .request(ClientAction::LatestSessionAt { cwd })
            .await?
        {
            ServerResult::SessionMatch(Some(chat)) => return Ok(Some(chat.id)),
            ServerResult::SessionMatch(None) => {}
            _ => return Err("the remote daemon did not return the current chat".into()),
        }
    }
    let action = EnvironmentStore::create_session_with(
        &paths.state,
        directory.as_deref().unwrap_or_else(|| Path::new(".")),
        false,
        SessionCreation {
            name: selection.chat.unwrap_or_default(),
            ..SessionCreation::default()
        },
    )?;
    // This command runs once. If the reply is lost the next invocation
    // can select the chat the daemon created.
    match client.request(action.clone()).await {
        Ok(ServerResult::Command(outcome)) => match outcome.result {
            CommandResult::Session(session) => Ok(Some(session.id)),
            _ => Err("the remote daemon did not confirm chat creation".into()),
        },
        Ok(_) => Err("the remote daemon did not return a command receipt".into()),
        Err(error) => {
            if let RuntimeError::Remote(ref reason) = error {
                EnvironmentStore::discard_refused_creation(&paths.state, &action, reason);
            }
            Err(error.into())
        }
    }
}

pub(crate) async fn find(client: &mut Client, name: &str, cwd: Option<&Path>) -> Result<SessionId> {
    if let Ok(session_id) = name.parse::<SessionId>() {
        let ServerResult::Session(session) = client
            .request(ClientAction::GetSession { session_id })
            .await?
        else {
            return Err("the remote daemon did not return a chat".into());
        };
        if session.id != session_id || session.archived || !in_directory(&session, cwd) {
            return Err("that session is unavailable in the selected remote directory".into());
        }
        return Ok(session_id);
    }
    let mut before = None;
    let mut found = None;
    loop {
        let ServerResult::Sessions(page) = client
            .request(ClientAction::ListSessionPage { before, limit: 100 })
            .await?
        else {
            return Err("the remote daemon did not return a chat list".into());
        };
        let Some(last) = page.last() else { break };
        let cursor = SessionCursor {
            id: last.id,
            updated_at: last.updated_at,
        };
        if before == Some(cursor) {
            return Err("remote chat list did not advance".into());
        }
        before = Some(cursor);
        for chat in &page {
            if !chat.archived
                && chat.parent_id.is_none()
                && chat.name == name
                && in_directory(chat, cwd)
            {
                if found.is_some_and(|id| id != chat.id) {
                    return Err("several remote chats have that name. Specify --dir or use the full session ID.".into());
                }
                found = Some(chat.id);
            }
        }
    }
    found.ok_or_else(|| {
        "no matching remote chat. Use the host alone to pick a chat or --new to create one.".into()
    })
}

fn in_directory(chat: &Session, cwd: Option<&Path>) -> bool {
    cwd.is_none_or(|path| Path::new(&chat.cwd) == path)
}
