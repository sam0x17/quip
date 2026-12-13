//! `ResolveSession` names persistent chats only: the daemon answers it from
//! the persistent journal, never finds an ephemeral chat, and refuses it on
//! a connection bound to an ephemeral chat, as it refuses other operations
//! that need a persistent chat there.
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

    let Err(RuntimeError::Remote(error)) =
        bounded(bound.request(resolve(&fixture, persistent.id))).await
    else {
        panic!("a connection bound to an ephemeral chat cannot resolve a reference");
    };
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(error.message, "this operation requires a persistent chat");
    // The refusal leaves the binding as it was.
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

    let ServerResult::SessionMatch(found) =
        ask(&mut client, resolve(&fixture, persistent.id)).await
    else {
        panic!("expected a session match");
    };
    assert_eq!(found.map(|session| session.id), Some(persistent.id));
    let ServerResult::SessionMatch(found) = ask(&mut client, resolve(&fixture, ephemeral.id)).await
    else {
        panic!("expected a session match");
    };
    assert_eq!(found, None);
    drop((client, bound));
    daemon.stop().await;
}
