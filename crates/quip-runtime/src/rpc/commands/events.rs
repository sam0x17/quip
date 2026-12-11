//! `subscribe`, which changes the event stream or rewinds it.

use super::{Data, Outcome, fields};
use crate::rpc::{Shared, events::Change, unexpected};
use quip_types::{ClientAction, EventSequence, ServerResult, rpc::RpcError};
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
async fn session_head(shared: &Arc<Shared>) -> Result<EventSequence, RpcError> {
    let heads = ClientAction::WaitEvents {
        session_id: shared.pool.binding.session_id,
        after: 0,
        limit: 0,
        preview: None,
        wait_ms: 0,
    };
    match shared.pool.control(heads).await? {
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
    shared.pool.binding.check()?;
    let head = session_head(shared).await?;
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
    let cursor = shared.events.subscribe(change, after).await?;
    Ok(Data::Value(json!({"cursor": cursor, "head": head})))
}
