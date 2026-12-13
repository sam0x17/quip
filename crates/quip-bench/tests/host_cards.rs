//! The picker's cards and the chat `quip continue` opens on the `host-heavy`
//! fixture: every chat's card read up to a hundred in one request against
//! the same card read one request each (performance design R-P6), and the
//! newest chat in the fixture's project found in one request against the
//! chat list walked page by page (R-P14).

use quip_bench::{
    daemon::{self, JournalDaemon},
    fixtures::FixtureCache,
    guard::Guard,
    synth::{DEFAULT_SEED, Profile},
};
use quip_runtime::{Client, RuntimePaths};
use quip_store::Store;
use quip_test_support::dirs::RuntimeDirs;
use quip_types::{
    ClientAction, MAX_SESSION_CARDS, ServerResult, Session, SessionCardEntry, SessionCursor,
    SessionId,
};
use std::{collections::HashSet, path::Path};

/// Every page of a chat list, from the newest chat on.
fn pages(mut page: impl FnMut(Option<SessionCursor>) -> Vec<Session>) -> Vec<Session> {
    let mut chats = Vec::new();
    let mut before = None;
    loop {
        let next = page(before);
        let Some(last) = next.last() else {
            return chats;
        };
        before = Some(SessionCursor {
            updated_at: last.updated_at,
            id: last.id,
        });
        chats.extend(next);
    }
}

/// The chats the chat list shows, newest first, and every chat in the
/// journal at `path`: those, then each deleted chat with its sub-agents'.
fn every_chat(path: &Path) -> (Vec<Session>, Vec<SessionId>) {
    let store = Store::open(path).unwrap();
    let live = pages(|before| store.list_sessions_page(before, 100).unwrap());
    let deleted = pages(|before| store.list_archived_sessions_page(before, 100).unwrap());
    let mut chats: Vec<_> = live.iter().map(|chat| chat.id).collect();
    for root in deleted {
        let family = store.session_family(root.id).unwrap();
        chats.extend(family.iter().map(|chat| chat.id));
    }
    (live, chats)
}

async fn ask(client: &mut Client, action: ClientAction) -> ServerResult {
    client.request(action).await.unwrap()
}

#[test]
#[ignore = "reads host-heavy from the default fixture cache, which it builds when absent; run with --ignored"]
fn host_heavy_cards_and_continued_chat_match_the_reads_they_replace() {
    let cache = FixtureCache::open(
        FixtureCache::default_root().unwrap(),
        Guard::from_environment().unwrap(),
    )
    .unwrap();
    let fixture = cache.fixture(Profile::HostHeavy, DEFAULT_SEED).unwrap();
    let dirs = RuntimeDirs::new("host-cards");
    let state = fixture.copy_state(&dirs.state).unwrap();
    let (live, chats) = every_chat(&state.join("journal.sqlite3"));
    assert!(chats.len() >= fixture.manifest.stats.sessions);
    assert_eq!(
        chats.iter().collect::<HashSet<_>>().len(),
        chats.len(),
        "no chat is listed twice"
    );
    let paths = RuntimePaths::new(&dirs.state, &dirs.config).unwrap();
    daemon::adopt(&paths).unwrap();
    let daemon = JournalDaemon::start(paths.clone()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut client = Client::connect(&paths).await.unwrap();
        let mut one_by_one = Vec::new();
        for &session_id in &chats {
            let ServerResult::SessionCard(card) =
                ask(&mut client, ClientAction::GetSessionCard { session_id }).await
            else {
                panic!("a card request answers with a card");
            };
            one_by_one.push(SessionCardEntry { session_id, card });
        }
        // As the picker asks: the chats a reply leaves for later, as one
        // that reached its time bound on a cold page cache does, come
        // first in the next request.
        let mut together = Vec::new();
        let mut listed = chats.clone();
        while !listed.is_empty() {
            let ids: Vec<_> = listed
                .drain(..listed.len().min(MAX_SESSION_CARDS))
                .collect();
            let ServerResult::SessionCards { cards, more } =
                ask(&mut client, ClientAction::ListSessionCards { ids }).await
            else {
                panic!("a request for cards answers with cards");
            };
            assert!(!cards.is_empty(), "a reply holds at least one card");
            together.extend(cards);
            listed.splice(0..0, more);
        }
        assert_eq!(together.len(), one_by_one.len());
        for (together, alone) in together.iter().zip(&one_by_one) {
            assert_eq!(together, alone, "the card of {}", alone.session_id);
        }

        // The chat an older terminal found walking the list: the target,
        // below 4,000 newer chats elsewhere and 32 newer sub-agents'.
        let project = fixture.project();
        let walked = live
            .iter()
            .find(|chat| chat.parent_id.is_none() && Path::new(&chat.cwd) == project)
            .map(|chat| chat.id);
        assert_eq!(walked, Some(fixture.manifest.target.session_id));
        let cwd = project.to_str().unwrap().to_owned();
        let ServerResult::SessionMatch(found) =
            ask(&mut client, ClientAction::LatestSessionAt { cwd }).await
        else {
            panic!("a continue lookup answers with a chat or none");
        };
        assert_eq!(found.map(|chat| chat.id), walked);
    });
    drop(daemon);
}
