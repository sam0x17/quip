//! The daemon reads behind the records and answers the RPC builds, kept out
//! of the pure shaping code.
//!
//! The chat's model context is counted by one projection, so the count is
//! kept for the branch and context revision it was read at and read again
//! only when either moves: polling `get_state` costs no projection.

use super::{pool::Lease, unexpected};
use quip_types::{
    BlobRef, Branch, BranchId, ClientAction, MAX_BLOB_CHUNK_BYTES, Revision, ServerResult, Session,
    SessionId,
    rpc::{RpcError, RpcErrorCode},
};
use std::{collections::HashMap, sync::Mutex};

#[derive(Default)]
pub(crate) struct Hydrator {
    messages: Mutex<Option<(BranchId, Revision, u32)>>,
}

impl Hydrator {
    /// The number of messages in the chat's model context.
    pub async fn message_count(
        &self,
        lease: &mut Lease,
        session_id: SessionId,
        branch: &Branch,
    ) -> Result<u32, RpcError> {
        if let Some((branch_id, revision, total)) = *self.messages.lock().expect("count lock")
            && branch_id == branch.id
            && revision == branch.context_revision
        {
            return Ok(total);
        }
        let ServerResult::Context(page) = lease
            .request(ClientAction::ReadContext {
                session_id,
                offset: 0,
                limit: 0,
            })
            .await?
        else {
            return Err(unexpected("context count"));
        };
        self.remember(page.branch_id, page.context_revision, page.total);
        Ok(page.total)
    }

    /// Keeps a count read with a page of messages.
    pub fn remember(&self, branch_id: BranchId, revision: Revision, total: u32) {
        *self.messages.lock().expect("count lock") = Some((branch_id, revision, total));
    }
}

/// The chat and its active branch.
pub(crate) async fn chat(
    lease: &mut Lease,
    session_id: SessionId,
) -> Result<(Session, Branch), RpcError> {
    let ServerResult::Session(session) = lease
        .request(ClientAction::GetSession { session_id })
        .await?
    else {
        return Err(unexpected("chat"));
    };
    let ServerResult::Branch(branch) = lease
        .request(ClientAction::GetBranch {
            branch_id: session.active_branch,
        })
        .await?
    else {
        return Err(unexpected("branch"));
    };
    Ok((session, branch))
}

/// Reads stored blobs whole, each once, failing with `too_large` before
/// reading when together they exceed `budget` bytes.
pub(crate) async fn blob_bodies<'a>(
    lease: &mut Lease,
    sources: impl IntoIterator<Item = &'a BlobRef>,
    budget: u64,
    hint: &str,
) -> Result<HashMap<String, Vec<u8>>, RpcError> {
    let mut wanted: HashMap<&str, &BlobRef> = HashMap::new();
    for source in sources {
        wanted.entry(&source.sha256).or_insert(source);
    }
    let total = wanted.values().fold(0_u64, |total, source| {
        total.saturating_add(source.byte_length)
    });
    if total > budget {
        return Err(RpcError::new(
            RpcErrorCode::TooLarge,
            format!(
                "The stored text and images are larger than {} MiB; {hint}",
                budget / (1024 * 1024)
            ),
        ));
    }
    let mut bodies = HashMap::with_capacity(wanted.len());
    for source in wanted.into_values() {
        bodies.insert(source.sha256.clone(), read_blob(lease, source).await?);
    }
    Ok(bodies)
}

/// Reads one stored blob whole, checking every chunk against its reference.
pub(crate) async fn read_blob(lease: &mut Lease, source: &BlobRef) -> Result<Vec<u8>, RpcError> {
    let mut body = Vec::with_capacity(usize::try_from(source.byte_length).unwrap_or(0));
    while (body.len() as u64) < source.byte_length {
        let offset = body.len() as u64;
        let ServerResult::BlobChunk {
            reference,
            offset: read,
            bytes,
        } = lease
            .request(ClientAction::ReadBlob {
                reference: source.clone(),
                offset,
                length: MAX_BLOB_CHUNK_BYTES,
            })
            .await?
        else {
            return Err(unexpected("blob"));
        };
        if &reference != source
            || read != offset
            || bytes.is_empty()
            || bytes.len() as u64 > source.byte_length - offset
        {
            return Err(RpcError::new(
                RpcErrorCode::Internal,
                "the daemon returned an invalid blob chunk",
            ));
        }
        body.extend_from_slice(&bytes);
    }
    Ok(body)
}
