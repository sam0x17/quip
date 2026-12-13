//! The picker's cards (performance design R-P6): up to 100 chats' cards in
//! one request, read again for the chats a reply leaves out, and one request
//! per chat for a daemon that cannot read that request.

use super::*;

/// Persistent chats, newest first, each a minute older than the one before.
fn chats(count: usize) -> Vec<Session> {
    (0..count)
        .map(|index| {
            let (mut session, _) = session();
            session.name = String::new();
            session.updated_at = 1_000_000_000 - index as u64 * 60_000;
            session
        })
        .collect()
}

/// The card of the chat whose prompt is `prompt`.
fn card(prompt: &str) -> SessionCard {
    SessionCard {
        active_run: None,
        first_prompt: Some(prompt.into()),
        message_count: 1,
        shell: None,
        goal: None,
        agent: None,
        mail: None,
    }
}

fn prompt(chats: &[Session], id: SessionId) -> String {
    let index = chats.iter().position(|chat| chat.id == id).unwrap();
    format!("Prompt {index}")
}

/// Serves the picker's connection with `answer` until the picker closes
/// it, and returns the requests it got.
fn serve(
    listener: UnixListener,
    mut answer: impl FnMut(&ClientAction) -> Result<ServerResult, ProtocolError> + Send + 'static,
) -> tokio::task::JoinHandle<Vec<ClientAction>> {
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let mut seen = Vec::new();
        loop {
            let mut line = String::new();
            if stream.read_line(&mut line).await.unwrap() == 0 {
                return seen;
            }
            let request: ClientRequest = serde_json::from_str(&line).unwrap();
            let result = answer(&request.action);
            seen.push(request.action.clone());
            reply_result(&mut stream, &request, result).await;
        }
    })
}

/// The listing's pages of 100, newest first, then no more.
fn page(chats: &[Session], before: Option<SessionCursor>) -> ServerResult {
    let start = before.map_or(0, |cursor| {
        chats.iter().position(|chat| chat.id == cursor.id).unwrap() + 1
    });
    ServerResult::Sessions(chats.iter().skip(start).take(100).cloned().collect())
}

async fn open_picker(paths: RuntimePaths) -> Vec<PickerRow> {
    let mut worker = worker(paths);
    let (updates, mut rx) = mpsc::channel(8);
    worker.updates = updates;
    worker.picker().await.unwrap();
    match rx.recv().await {
        Some(Update::Picker(rows)) => rows,
        _ => panic!("expected the picker"),
    }
}

/// 250 chats take three card requests, newest first. A reply that leaves
/// 40 chats out, as one past a page of JSON does, has them asked first in
/// the next request. The ephemeral chat's card still comes alone, a chat
/// the daemon no longer holds keeps none, and no chat needs a request of
/// its own.
#[tokio::test]
async fn the_picker_reads_a_hundred_cards_in_one_request() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, paths, listener) = fixture();
        let listed = chats(250);
        let (mut ephemeral, _) = session();
        ephemeral.name = String::new();
        let gone = listed[200].id;
        let chats = listed.clone();
        let private = ephemeral.clone();
        let server = serve(listener, move |action| {
            Ok(match action {
                ClientAction::ListSessionPage { before, limit } => {
                    assert_eq!(*limit, 100);
                    page(&chats, *before)
                }
                ClientAction::ListEphemeral => ServerResult::Sessions(vec![private.clone()]),
                ClientAction::ListSessionCards { ids } => {
                    let (shown, more) = if ids.len() == 100 && ids[0] == chats[0].id {
                        ids.split_at(60)
                    } else {
                        (ids.as_slice(), &[][..])
                    };
                    ServerResult::SessionCards {
                        cards: shown
                            .iter()
                            .filter(|id| **id != gone)
                            .map(|id| SessionCardEntry {
                                session_id: *id,
                                card: card(&prompt(&chats, *id)),
                            })
                            .collect(),
                        more: more.to_vec(),
                    }
                }
                ClientAction::GetSessionCard { session_id } if *session_id == private.id => {
                    ServerResult::SessionCard(card("Private"))
                }
                other => panic!("unexpected request {other:?}"),
            })
        });
        let rows = open_picker(paths).await;
        let seen = server.await.unwrap();

        let batches: Vec<_> = seen
            .iter()
            .filter_map(|action| match action {
                ClientAction::ListSessionCards { ids } => Some(ids.clone()),
                _ => None,
            })
            .collect();
        let ids: Vec<_> = listed.iter().map(|chat| chat.id).collect();
        let second: Vec<_> = ids[60..160].to_vec();
        assert_eq!(batches, [ids[..100].to_vec(), second, ids[160..].to_vec()]);
        assert_eq!(
            seen.iter()
                .filter(|action| matches!(action, ClientAction::GetSessionCard { .. }))
                .count(),
            1
        );
        // The chat without a card, which has no name either, is not shown.
        assert_eq!(rows.len(), 250);
        for row in &rows {
            let expected = if row.session.id == ephemeral.id {
                assert!(row.ephemeral);
                "Private".to_owned()
            } else {
                prompt(&listed, row.session.id)
            };
            assert_eq!(row.first_prompt.as_deref(), Some(expected.as_str()));
            assert_eq!(row.message_count, 1);
        }
        assert!(rows.iter().all(|row| row.session.id != gone));
    })
    .await
    .unwrap();
}

/// A daemon that cannot read the request, and one whose reply would leave
/// every chat for later, get one card request per chat, as before.
#[tokio::test]
async fn the_picker_asks_chat_by_chat_when_cards_do_not_come_together() {
    for refusal in [true, false] {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (_directory, paths, listener) = fixture();
            let listed = chats(3);
            let chats = listed.clone();
            let server = serve(listener, move |action| match action {
                ClientAction::ListSessionPage { before, .. } => Ok(page(&chats, *before)),
                ClientAction::ListEphemeral => Ok(ServerResult::Sessions(Vec::new())),
                ClientAction::ListSessionCards { ids } if refusal => {
                    assert_eq!(ids.len(), 3);
                    Err(ProtocolError::new(
                        ErrorCode::InvalidRequest,
                        "unknown variant `list_session_cards`",
                    ))
                }
                ClientAction::ListSessionCards { ids } => Ok(ServerResult::SessionCards {
                    cards: Vec::new(),
                    more: ids.clone(),
                }),
                ClientAction::GetSessionCard { session_id } => Ok(ServerResult::SessionCard(card(
                    &prompt(&chats, *session_id),
                ))),
                other => panic!("unexpected request {other:?}"),
            });
            let rows = open_picker(paths).await;
            let seen = server.await.unwrap();
            assert_eq!(
                seen.iter()
                    .filter(|action| matches!(action, ClientAction::ListSessionCards { .. }))
                    .count(),
                1
            );
            assert_eq!(
                seen.iter()
                    .filter(|action| matches!(action, ClientAction::GetSessionCard { .. }))
                    .count(),
                3
            );
            assert_eq!(rows.len(), 3);
            for row in &rows {
                let expected = prompt(&listed, row.session.id);
                assert_eq!(row.first_prompt.as_deref(), Some(expected.as_str()));
            }
        })
        .await
        .unwrap();
    }
}
