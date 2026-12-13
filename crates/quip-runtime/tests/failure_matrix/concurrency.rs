use super::*;
use std::sync::Arc;
use tokio::{sync::Barrier, task::JoinSet};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_clients_racing_one_revision_have_one_winner_and_a_gapless_event_stream() {
    const CLIENTS: usize = 8;
    const ROUNDS: u64 = 50;
    let dirs = RuntimeDirs::new("race");
    let paths = paths(&dirs);
    let (daemon, mut reader) = DaemonFixture::start(&paths).await;
    let id = SessionId::new();
    let create = CommandRequest::new(Command::CreateSession {
        id,
        branch_id: BranchId::new(),
        parent_id: None,
        cwd: dirs.cwd.to_str().unwrap().into(),
        name: "initial".into(),
        environment: None,
        tools: None,
    });
    let ServerResult::Command(created) =
        ask(&mut reader, ClientAction::Execute(Box::new(create))).await
    else {
        panic!("expected session receipt")
    };
    let mut clients = Vec::new();
    for _ in 0..CLIENTS {
        clients.push(bounded(Client::connect(&paths)).await.unwrap());
    }
    let mut names = Vec::new();
    for revision in 0..ROUNDS {
        let barrier = Arc::new(Barrier::new(CLIENTS));
        let mut round = JoinSet::new();
        for (index, mut client) in clients.drain(..).enumerate() {
            let barrier = barrier.clone();
            round.spawn(async move {
                let name = format!("round {revision} client {index}");
                let request = CommandRequest::new(Command::RenameSession {
                    session_id: id,
                    expected_revision: revision,
                    name: name.clone(),
                });
                barrier.wait().await;
                let result = client
                    .request(ClientAction::Execute(Box::new(request)))
                    .await;
                (client, name, result)
            });
        }
        let mut winners = Vec::new();
        while let Some(joined) = bounded(round.join_next()).await {
            let (client, name, result) = joined.unwrap();
            clients.push(client);
            match result {
                Ok(ServerResult::Command(outcome)) => {
                    let CommandResult::Session(session) = outcome.result else {
                        panic!("expected rename")
                    };
                    assert_eq!(session.metadata_revision, revision + 1);
                    assert_eq!(session.name, name);
                    winners.push(name);
                }
                Err(RuntimeError::Remote(error)) => assert_eq!(error.code, ErrorCode::Conflict),
                other => panic!("unexpected rename result: {other:?}"),
            }
        }
        assert_eq!(winners.len(), 1);
        assert_eq!(clients.len(), CLIENTS);
        names.extend(winners);
    }
    let ServerResult::Session(chat) =
        ask(&mut reader, ClientAction::GetSession { session_id: id }).await
    else {
        panic!("expected session")
    };
    assert_eq!(chat.metadata_revision, ROUNDS);
    assert_eq!(cursor(&mut reader).await, created.last_event + ROUNDS);
    let ServerResult::Events(events) = ask(
        &mut reader,
        ClientAction::ReadEvents {
            after: created.last_event,
            limit: 100,
        },
    )
    .await
    else {
        panic!("expected event page")
    };
    assert_eq!(events.len(), names.len());
    for (index, (event, name)) in events.into_iter().zip(names).enumerate() {
        let metadata_revision = index as u64 + 1;
        assert_eq!(event.sequence, created.last_event + metadata_revision);
        assert_eq!(event.session_id, id);
        assert_eq!(
            event.event,
            Event::SessionRenamed {
                name,
                metadata_revision
            }
        );
    }
    drop(clients);
    drop(reader);
    daemon.stop().await;
    consistent(&paths.database());
}
