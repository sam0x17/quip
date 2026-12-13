//! `subscribe`, which changes the event stream or rewinds it, and
//! `get_events`, which pages the bound chat's journal events.

use super::{Data, Outcome, fields};
use crate::rpc::{Shared, events::Change, pool::Pool, unexpected};
use quip_types::{
    ClientAction, EventSequence, ServerResult,
    rpc::{RPC_EVENT_PAGE_LIMIT, RpcError},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Images {
    Ref,
    Inline,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Subscribe {
    after: Option<EventSequence>,
    session_events: Option<bool>,
    journal: Option<bool>,
    previews: Option<bool>,
    images: Option<Images>,
}

/// The chat's journal head, read on the control connection.
pub(super) async fn session_head(pool: &Arc<Pool>) -> Result<EventSequence, RpcError> {
    let heads = ClientAction::WaitEvents {
        session_id: pool.binding.session_id,
        after: 0,
        limit: 0,
        preview: None,
        wait_ms: 0,
    };
    match pool.control(heads).await? {
        ServerResult::EventWait(wait) => Ok(wait.session_head),
        _ => Err(unexpected("event")),
    }
}

/// Changes what the event stream writes; the fields a command leaves out
/// keep their values. With `after`, the stream writes `resync {reason:
/// "replay"}` and continues from that journal cursor, which must not be past
/// the chat's head; session events resume at the next run that starts.
/// Answers the cursor the stream continues from and the chat's head.
pub(super) async fn subscribe(shared: &Arc<Shared>, record: Value) -> Outcome {
    let Subscribe {
        after,
        session_events,
        journal,
        previews,
        images,
    } = fields("subscribe", record)?;
    let pool = shared.pool();
    pool.binding.check()?;
    let head = session_head(&pool).await?;
    if let Some(after) = after
        && after > head
    {
        return Err(RpcError::invalid_request(format!(
            "after {after} is past the chat's newest event, {head}"
        )));
    }
    let change = Change {
        session_events,
        journal,
        previews,
        inline_images: images.map(|images| images == Images::Inline),
    };
    // A cursor from another chat's journal means nothing to the stream.
    let cursor = shared
        .events
        .subscribe(change, pool.binding.generation, after)
        .await?;
    Ok(Data::Value(json!({"cursor": cursor, "head": head})))
}

#[derive(Deserialize)]
struct GetEvents {
    after: EventSequence,
    limit: Option<u32>,
}

/// The bound chat's journal events after `after`, oldest first, in their
/// native form: at most `limit` of them, up to 256, and the chat's head.
pub(super) async fn get_events(shared: &Arc<Shared>, record: Value) -> Outcome {
    let GetEvents { after, limit } = fields("get_events", record)?;
    let pool = shared.pool();
    let mut lease = pool.general().await?;
    let page = ClientAction::WaitEvents {
        session_id: pool.binding.session_id,
        after,
        limit: limit
            .unwrap_or(RPC_EVENT_PAGE_LIMIT)
            .min(RPC_EVENT_PAGE_LIMIT),
        preview: None,
        wait_ms: 0,
    };
    let ServerResult::EventWait(wait) = lease.request(page).await? else {
        return Err(unexpected("event"));
    };
    Ok(Data::Value(
        json!({"events": wait.events, "head": wait.session_head}),
    ))
}
