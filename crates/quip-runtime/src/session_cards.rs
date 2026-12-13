//! The picker's chat cards: one chat's (`GetSessionCard`) and up to
//! [`MAX_SESSION_CARDS`] chats' in one journal job (`ListSessionCards`,
//! performance R-P6), which both read the same way.

use crate::{execution::goals, now_ms};
use quip_store::{BlobStore, MailView, Store, StoreError};
use quip_types::*;

/// A chat's card: the journal's summary of it, its goal and its mail badges.
pub(crate) fn card(
    store: &Store,
    blobs: &BlobStore,
    view: MailView,
    session_id: SessionId,
) -> Result<SessionCard, StoreError> {
    let mut card = store.session_card(session_id)?;
    card.goal = goals::session_card_goal(store, blobs, session_id)?;
    card.mail = store.mail_badges(session_id, view, now_ms())?;
    Ok(card)
}

/// The cards of `ids` in the order asked, within [`MAX_PAGE_BYTES`] of JSON
/// with the first card always included. The chats left out after that bound
/// are named in `more`; a chat the journal does not hold is skipped.
pub(crate) fn cards(
    store: &Store,
    blobs: &BlobStore,
    view: MailView,
    ids: Vec<SessionId>,
) -> Result<ServerResult, StoreError> {
    if ids.len() > MAX_SESSION_CARDS {
        return Err(StoreError::Invalid(format!(
            "a card request names at most {MAX_SESSION_CARDS} chats"
        )));
    }
    let mut cards = Vec::with_capacity(ids.len());
    let mut more = Vec::new();
    let mut bytes = 0;
    for session_id in ids {
        if !more.is_empty() {
            more.push(session_id);
            continue;
        }
        match store.get_session(session_id) {
            Ok(_) => {}
            Err(StoreError::NotFound { .. }) => continue,
            Err(error) => return Err(error),
        }
        let entry = SessionCardEntry {
            session_id,
            card: card(store, blobs, view, session_id)?,
        };
        let size = serde_json::to_vec(&entry)?.len();
        if !cards.is_empty() && bytes + size > MAX_PAGE_BYTES {
            more.push(session_id);
            continue;
        }
        bytes += size;
        cards.push(entry);
    }
    Ok(ServerResult::SessionCards { cards, more })
}
