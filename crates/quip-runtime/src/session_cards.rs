//! The picker's chat cards: up to [`MAX_SESSION_CARDS`] chats' in one
//! request (`ListSessionCards`, performance R-P6). Each card is a journal job
//! of its own, so other clients' reads and agents' commits run between the
//! cards as they ran between the one-card requests (`GetSessionCard`) the
//! picker sent before, and a request stops after [`BUDGET`], so its reply
//! comes well within the two seconds a terminal waits for one.

use crate::{
    execution::{goals, protocol, store_error},
    journal::JournalHandle,
    now_ms,
};
use quip_store::{BlobStore, MailView, Store, StoreError};
use quip_types::*;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// How long one request reads cards before it names the chats it has not
/// read in `more`, which the picker asks for next. The first card is always
/// read. A hundred cards of the `host-heavy` fixture take about 35 ms, so
/// only large chats outside the page cache or a busy journal reach it.
const BUDGET: Duration = Duration::from_millis(250);

/// The journal summary, plus the goal and mail badges for a saved chat.
/// `GetSessionCard`'s arm in `server.rs` reads the same three parts on its
/// own, and the daemon's tests compare the two requests' cards.
fn card(
    store: &Store,
    blobs: &BlobStore,
    view: MailView,
    ephemeral: bool,
    session_id: SessionId,
) -> Result<Option<SessionCard>, StoreError> {
    // The summary already checks the requested session. Only its absence
    // skips a card. Missing data for a goal or mailbox remains an error.
    let read = if ephemeral {
        store.session_card(session_id).map(|card| (card, None))
    } else {
        store.picker_card(session_id, view, now_ms())
    };
    let (mut card, goal) = match read {
        Ok(parts) => parts,
        Err(StoreError::NotFound {
            kind: "session",
            id,
        }) if id == session_id.to_string() => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    card.goal = goals::render_card_goal(blobs, goal)?;
    Ok(Some(card))
}

/// Answers [`ClientAction::ListSessionCards`] from `journal`, the
/// connection's: the cards of `ids` in the order asked, within
/// [`MAX_PAGE_BYTES`] of JSON and [`BUDGET`], the first card always
/// included. The chats left out after either bound are named in `more`; a
/// chat the journal does not hold is skipped. On a connection bound to an
/// ephemeral chat (`ephemeral`), a card is the journal's summary alone, as
/// `GetSessionCard` reads an ephemeral chat's.
pub(crate) async fn cards(
    journal: &JournalHandle,
    blobs: &Arc<BlobStore>,
    view: MailView,
    ephemeral: bool,
    ids: Vec<SessionId>,
) -> Result<ServerResult, ProtocolError> {
    read(journal, blobs, view, ephemeral, ids, BUDGET).await
}

/// [`cards`] within `budget`.
async fn read(
    journal: &JournalHandle,
    blobs: &Arc<BlobStore>,
    view: MailView,
    ephemeral: bool,
    ids: Vec<SessionId>,
    budget: Duration,
) -> Result<ServerResult, ProtocolError> {
    if ids.len() > MAX_SESSION_CARDS {
        return Err(protocol(
            ErrorCode::InvalidRequest,
            format!("a card request names at most {MAX_SESSION_CARDS} chats"),
        ));
    }
    let started = Instant::now();
    let mut cards = Vec::with_capacity(ids.len());
    let mut more = Vec::new();
    let mut bytes = 0;
    for session_id in ids {
        if !more.is_empty() || (!cards.is_empty() && started.elapsed() >= budget) {
            more.push(session_id);
            continue;
        }
        let blobs = blobs.clone();
        let read = journal
            .call(move |store| card(store, &blobs, view, ephemeral, session_id))
            .await
            .map_err(store_error)?;
        let Some(card) = read else {
            continue;
        };
        let entry = SessionCardEntry { session_id, card };
        let size = serde_json::to_vec(&entry)
            .map_err(|error| store_error(error.into()))?
            .len();
        if !cards.is_empty() && bytes + size > MAX_PAGE_BYTES {
            more.push(session_id);
            continue;
        }
        bytes += size;
        cards.push(entry);
    }
    Ok(ServerResult::SessionCards { cards, more })
}

#[cfg(test)]
#[path = "session_cards_tests.rs"]
mod tests;
