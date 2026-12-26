//! Per-chat display preferences. Never write an agent record, emit mail,
//! or change how the model and name lookups see the family.

use super::{JournalHandle, Store, protocol, store_error};
use crate::settings::{SettingsError, SettingsResult, filesystem::Directory};
use quip_types::*;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

type Marker = (AgentId, Revision);
type Reply = Result<ServerResult, ProtocolError>;
const DIRECTORY: &str = "agent-lists";
// A compact [UUID, u64] pair plus its separator takes at most 62 bytes.
const MAX_BYTES: usize = Store::MAX_CLEARED_AGENTS * 64 + 2;

fn read(directory: &Directory, name: &str) -> SettingsResult<Vec<Marker>> {
    let Some(bytes) = directory.read(name, MAX_BYTES)? else {
        return Ok(Vec::new());
    };
    let invalid = || SettingsError::Invalid("invalid cleared agent list");
    let markers: Vec<Marker> = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if markers.len() > Store::MAX_CLEARED_AGENTS || !markers.windows(2).all(|w| w[0].0 < w[1].0) {
        return Err(invalid());
    }
    Ok(markers)
}

fn load(state: &Path, parent: SessionId) -> SettingsResult<Vec<Marker>> {
    let Some(root) = Directory::open(state)? else {
        return Ok(Vec::new());
    };
    let Some(directory) = root.child(DIRECTORY, false)? else {
        return Ok(Vec::new());
    };
    read(&directory, &parent.to_string())
}

fn save(state: &Path, parent: SessionId, snapshot: Vec<Marker>) -> SettingsResult<u32> {
    if snapshot.is_empty() {
        return Ok(0);
    }
    let name = parent.to_string();
    let directory = Directory::open(state)?
        .ok_or(SettingsError::Missing)?
        .child(DIRECTORY, true)?
        .ok_or(SettingsError::Missing)?;
    let _lock = directory.try_lock(&format!("{name}.lock"))?;
    // A concurrent clear can finish first. Keep later revisions and retain
    // markers for agents that are temporarily answering a question.
    let mut saved: BTreeMap<_, _> = read(&directory, &name)?.into_iter().collect();
    let mut count = 0;
    for (id, revision) in snapshot {
        if saved.get(&id).is_none_or(|&previous| previous < revision) {
            saved.insert(id, revision);
            count += 1;
        }
    }
    if saved.len() > Store::MAX_CLEARED_AGENTS {
        return Err(SettingsError::Invalid("too many cleared agents"));
    }
    if count > 0 {
        let bytes = serde_json::to_vec(&saved.into_iter().collect::<Vec<_>>())
            .map_err(|_| SettingsError::Invalid("cannot encode cleared agent list"))?;
        directory.write(&name, &bytes, || Ok(()))?;
    }
    Ok(count)
}

fn unavailable() -> ProtocolError {
    protocol(
        ErrorCode::Internal,
        "Could not access the cleared agent list. Use /agents history for the full list.",
    )
}

// Keep the normal list's backpressure. In particular a disconnected
// terminal must not be waiting to enqueue a clear after the queue fills.
async fn query<T: Send + 'static>(
    journal: &JournalHandle,
    read: impl FnOnce(&Store) -> quip_store::Result<T> + Send + 'static,
) -> Result<T, ProtocolError> {
    use crate::perf_trace::daemon::Job;
    use tokio::sync::{mpsc::error::TrySendError, oneshot};

    let (reply, response) = oneshot::channel();
    let job = Job::begin();
    journal
        .0
        .try_send(Box::new(move |store| {
            let _ = reply.send(Job::run(job, || read(store)));
        }))
        .map_err(|error| match error {
            TrySendError::Full(_) => protocol(ErrorCode::Busy, "Quip is busy. Try again shortly."),
            TrySendError::Closed(_) => unavailable(),
        })?;
    response
        .await
        .map_err(|_| unavailable())?
        .map_err(store_error)
}

pub(super) async fn clear(
    journal: &JournalHandle,
    state: PathBuf,
    parent: SessionId,
    permit: crate::lifecycle::Activity,
) -> Reply {
    let snapshot = query(journal, move |store| store.clearable_agents(parent)).await?;
    let owner = journal.clone();
    tokio::task::spawn_blocking(move || {
        let (_owner, _permit) = (owner, permit);
        save(&state, parent, snapshot)
    })
    .await
    .map_err(|_| unavailable())?
    .map(ServerResult::AgentListCleared)
    .map_err(|error| match error {
        SettingsError::Io(error) if error.kind() == std::io::ErrorKind::WouldBlock => protocol(
            ErrorCode::Busy,
            "Another terminal is clearing this list. Check /agents.",
        ),
        _ => unavailable(),
    })
}

pub(super) async fn list(
    journal: &JournalHandle,
    state: PathBuf,
    parent: SessionId,
    after: Option<AgentId>,
    limit: u32,
) -> Reply {
    let cleared = tokio::task::spawn_blocking(move || load(&state, parent))
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())?;
    query(journal, move |store| {
        store.listed_agents(parent, after, limit, &cleared)
    })
    .await
    .map(ServerResult::Agents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{MetadataExt, symlink},
    };

    #[tokio::test]
    async fn a_full_queue_refuses_a_list_or_clear_without_waiting_for_space() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let journal = JournalHandle::new(tx);
        journal.0.try_send(Box::new(|_| {})).unwrap();
        let parent = SessionId::new();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            query(&journal, move |store| store.clearable_agents(parent)),
        )
        .await
        .unwrap();
        assert_eq!(result.unwrap_err().code, ErrorCode::Busy);
    }

    #[test]
    fn reads_are_passive_and_clears_are_private_to_the_parent() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let parent = SessionId::new();
        let first = AgentId::new();
        let second = AgentId::new();
        assert!(load(&state, parent).unwrap().is_empty());
        Directory::create(&state).unwrap();
        assert_eq!(save(&state, parent, vec![]).unwrap(), 0);
        assert!(load(&state, parent).unwrap().is_empty());
        assert!(!state.join(DIRECTORY).exists());
        assert_eq!(save(&state, parent, vec![(first, 2)]).unwrap(), 1);
        assert_eq!(save(&state, parent, vec![(first, 2)]).unwrap(), 0);
        assert_eq!(save(&state, parent, vec![(second, 9)]).unwrap(), 1);
        assert_eq!(save(&state, parent, vec![(first, 3)]).unwrap(), 1);
        assert_eq!(save(&state, parent, vec![(first, 1)]).unwrap(), 0);
        let mut expected = [(first, 3), (second, 9)];
        expected.sort();
        assert_eq!(load(&state, parent).unwrap(), expected);
        assert!(load(&state, SessionId::new()).unwrap().is_empty());
        let path = state.join(DIRECTORY).join(parent.to_string());
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn a_busy_corrupt_or_symlinked_list_is_never_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let directory = Directory::create(&state)
            .unwrap()
            .child(DIRECTORY, true)
            .unwrap()
            .unwrap();
        let parent = SessionId::new();
        let name = parent.to_string();
        let marker = (AgentId::new(), 1);
        let lock = directory.lock(&format!("{name}.lock")).unwrap();
        assert!(save(&state, parent, vec![marker]).is_err());
        drop(lock);
        let bytes = serde_json::to_vec(&[marker, marker]).unwrap();
        directory.write(&name, &bytes, || Ok(())).unwrap();
        assert!(load(&state, parent).is_err());
        assert!(save(&state, parent, vec![marker]).is_err());
        let path = state.join(DIRECTORY).join(&name);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let other = SessionId::new();
        let link = state.join(DIRECTORY).join(other.to_string());
        symlink(&path, &link).unwrap();
        assert!(load(&state, other).is_err());
        assert!(save(&state, other, vec![marker]).is_err());
        assert!(link.is_symlink());
    }
}
