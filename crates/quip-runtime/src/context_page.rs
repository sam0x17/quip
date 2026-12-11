//! `ReadContext`, a page read for the session RPC: a chat's model context as
//! the next turn's executor projects it, without the system prompt.

use crate::{
    execution::{protocol, store_error},
    journal::JournalHandle,
};
use quip_agent::{
    bridge::RequestOptions,
    executor::{ExecutorError, load_context},
};
use quip_store::{MAX_PAGE_BYTES, StoreError};
use quip_types::*;
use std::collections::BTreeMap;

/// Projections a read makes when another commit keeps changing the branch
/// under it.
const ATTEMPTS: usize = 3;

/// Answers a [`ClientAction::ReadContext`] from `journal`, the connection's:
/// an ephemeral chat's own when it is bound. The projection has the
/// executor's bounds, so it fails where a turn on this branch would.
pub(crate) async fn read_context(
    journal: &JournalHandle,
    session_id: SessionId,
    offset: u32,
    limit: u32,
) -> Result<ContextPage, ProtocolError> {
    read_context_within(
        journal,
        session_id,
        offset,
        limit,
        &RequestOptions::default(),
    )
    .await
}

/// As [`read_context`], projecting within `options`' bounds.
async fn read_context_within(
    journal: &JournalHandle,
    session_id: SessionId,
    offset: u32,
    limit: u32,
    options: &RequestOptions,
) -> Result<ContextPage, ProtocolError> {
    if limit > MAX_QUERY_ITEMS {
        return Err(protocol(
            ErrorCode::InvalidRequest,
            format!("query limit exceeds {MAX_QUERY_ITEMS}"),
        ));
    }
    let mut attempt = 1;
    let loaded = loop {
        let session = journal
            .call(move |store| store.get_session(session_id))
            .await
            .map_err(store_error)?;
        match load_context(journal, session.active_branch, options).await {
            Ok(loaded) => break loaded,
            // The branch moved between the projection's first and last read.
            Err(ExecutorError::Journal(StoreError::Conflict(_))) if attempt < ATTEMPTS => {
                attempt += 1;
            }
            Err(ExecutorError::Journal(error)) => return Err(store_error(error)),
            // The request is sound; the chat's context is past the executor's
            // bounds or cannot be projected, as a turn on it would find.
            Err(error) => return Err(protocol(ErrorCode::Conflict, error.to_string())),
        }
    };
    let projection = loaded.projection;
    let sources: Vec<NodeId> = projection.message_source_ids().collect();
    let total = u32::try_from(projection.messages.len()).unwrap_or(u32::MAX);
    let mut page = Vec::new();
    let mut bytes = 0;
    for (message, node_id) in projection
        .messages
        .into_iter()
        .zip(sources)
        .skip(offset as usize)
        .take(limit as usize)
    {
        let size = encoded_len(&message);
        if !page.is_empty() && bytes + size > MAX_PAGE_BYTES {
            break;
        }
        bytes += size;
        page.push((node_id, message));
    }
    // Nodes never change, so this later read gives the times of the nodes
    // the projection read. A page has at most `limit` nodes.
    let mut nodes: Vec<NodeId> = page.iter().map(|(node_id, _)| *node_id).collect();
    nodes.sort_unstable();
    nodes.dedup();
    let times = if nodes.is_empty() {
        BTreeMap::new()
    } else {
        journal
            .call(move |store| {
                let times = store.session_node_times(session_id, &nodes)?;
                Ok(nodes.into_iter().zip(times).collect())
            })
            .await
            .map_err(store_error)?
    };
    let messages = page
        .into_iter()
        .map(|(node_id, message)| ContextMessage {
            node_id,
            created_at: times[&node_id],
            message,
        })
        .collect();
    Ok(ContextPage {
        branch_id: loaded.branch.id,
        context_revision: loaded.branch.context_revision,
        total,
        messages,
    })
}

/// The length of a message's JSON, without building it.
fn encoded_len(message: &Message) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    // A message has no map with keys JSON cannot write, so this cannot fail.
    let _ = serde_json::to_writer(&mut counter, message);
    counter.0
}

#[cfg(test)]
#[path = "context_page_tests.rs"]
mod tests;
