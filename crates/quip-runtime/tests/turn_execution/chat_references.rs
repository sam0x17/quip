//! Session references always search the persistent journal, including on
//! a connection that is currently bound to an ephemeral chat.
use super::*;

fn resolve(fixture: &Fixture, reference: impl ToString) -> ClientAction {
    ClientAction::ResolveSession {
        reference: reference.to_string(),
        cwd: fixture.cwd.to_str().unwrap().into(),
    }
}

#[tokio::test]
async fn a_chat_reference_names_persistent_chats_only() {
    let (_provider, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let persistent = fixture.session(&mut client).await;
    let mut bound = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let CommandResult::Session(ephemeral) =
        command(ask(&mut bound, fixture.ephemeral_create()).await).result
    else {
        panic!("expected an ephemeral chat");
    };

    for connection in [&mut bound, &mut client] {
        for (id, expected) in [(persistent.id, Some(persistent.id)), (ephemeral.id, None)] {
            let ServerResult::SessionMatch(found) = ask(connection, resolve(&fixture, id)).await
            else {
                panic!("expected a session match");
            };
            assert_eq!(found.map(|session| session.id), expected);
        }
    }
    // The lookup leaves the binding as it was.
    let ServerResult::Session(still) = ask(
        &mut bound,
        ClientAction::GetSession {
            session_id: ephemeral.id,
        },
    )
    .await
    else {
        panic!("expected the ephemeral chat");
    };
    assert_eq!(still.id, ephemeral.id);

    drop((client, bound));
    daemon.stop().await;
}
