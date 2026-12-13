use super::*;
use quip_runtime::{Client, RuntimePaths};
use quip_store::Store;
use quip_test_support::{
    bounded::bounded,
    fault::{Action, FaultPlan, wait_reached},
    journal::integrity,
    store_oracle::{AckLedger, consistent},
};
use quip_types::*;
use tokio::task::JoinSet;

pub(super) fn create(dirs: &RuntimeDirs, index: usize) -> CommandRequest {
    CommandRequest::new(quip_types::Command::CreateSession {
        id: SessionId::new(),
        branch_id: BranchId::new(),
        parent_id: None,
        cwd: dirs.cwd.to_str().unwrap().into(),
        name: format!("chat {index}"),
        environment: None,
        tools: None,
    })
}

pub(super) async fn client(dirs: &RuntimeDirs) -> Client {
    let paths = RuntimePaths::new(&dirs.state, &dirs.config).unwrap();
    bounded(Client::connect(&paths)).await.unwrap()
}

pub(super) async fn receipt(client: &mut Client, action: ClientAction) -> CommandOutcome {
    let ServerResult::Command(outcome) = bounded(client.request(action)).await.unwrap() else {
        panic!("expected command outcome")
    };
    *outcome
}

async fn cursor(client: &mut Client) -> EventSequence {
    let ServerResult::Status { last_event, .. } =
        bounded(client.request(ClientAction::Status)).await.unwrap()
    else {
        panic!("expected status")
    };
    last_event
}

fn wire(
    dirs: &RuntimeDirs,
    request: &CommandRequest,
    clients: &mut JoinSet<(CommandId, Option<CommandOutcome>)>,
) {
    let frame = ClientRequest {
        version: PROTOCOL_VERSION,
        request_id: request.id,
        action: ClientAction::Execute(Box::new(request.clone())),
    };
    let mut bytes = serde_json::to_vec(&frame).unwrap();
    bytes.push(b'\n');
    let mut cmd = cli(dirs);
    cmd.args(["rpc", "--raw-ipc"]);
    clients.spawn_blocking(move || {
        let output = run(&mut cmd, &bytes);
        if !output.status.success() {
            assert!(output.stdout.is_empty(), "{output:?}");
            assert!(!String::from_utf8_lossy(&output.stderr).contains("panicked"));
            return (frame.request_id, None);
        }
        let response: ServerResponse = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response.request_id, frame.request_id);
        let ServerResult::Command(outcome) = response.result.unwrap() else {
            panic!("expected receipt")
        };
        assert_eq!(outcome.command_id, frame.request_id);
        (frame.request_id, Some(*outcome))
    });
}

async fn crash(side: &str, kind: &str, hit: u32) {
    const CLIENTS: usize = 8;
    let dirs = RuntimeDirs::new("ack");
    let db = dirs.state.join("journal.sqlite3");
    let point = format!("journal.commit.{side}");
    let plan = FaultPlan::new()
        .daemon(&format!("{point}/{kind}"), Action::Pause)
        .on_hit(hit)
        .markers(dirs.path());
    let mut owner = daemon(&dirs, Some(&plan));
    owner.ready().await;
    let mut ledger = AckLedger::default();
    let mut requests = Vec::new();
    let mut replies = std::collections::HashMap::new();
    let mut rounds = [Vec::new(), Vec::new(), Vec::new()];
    for index in 0..CLIENTS {
        let request = create(&dirs, index);
        let quip_types::Command::CreateSession { id, branch_id, .. } = request.command else {
            unreachable!()
        };
        rounds[0].push(request);
        rounds[1].push(CommandRequest::new(quip_types::Command::RenameSession {
            session_id: id,
            expected_revision: 0,
            name: format!("renamed {index}"),
        }));
        rounds[2].push(CommandRequest::new(quip_types::Command::AppendNode {
            session_id: id,
            branch_id,
            expected_revision: 0,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(Role::User, "saved once")),
            lease: None,
            consume_mail: None,
        }));
    }
    let mut unsent = Vec::new();
    let mut killed = false;
    for round in rounds {
        if killed {
            unsent.extend(round);
            continue;
        }
        let mut clients = JoinSet::new();
        for request in &round {
            ledger.sent(request);
            wire(&dirs, request, &mut clients);
        }
        if round[0].command.name() == kind {
            assert_eq!(wait_reached(dirs.path(), &point, DEFAULT).await, owner.id());
            owner.sigkill();
            killed = true;
        }
        while let Some(reply) = bounded(clients.join_next()).await {
            let (id, outcome) = reply.unwrap();
            if let Some(outcome) = outcome {
                ledger.acknowledged(&outcome);
                assert!(replies.insert(id, outcome).is_none());
            } else {
                assert!(killed, "a client lost its reply before the kill");
            }
        }
        requests.extend(round);
    }
    assert!(killed && replies.len() < requests.len());
    integrity(&db).unwrap();
    consistent(&db);
    let mut store = Store::open(&db).unwrap();
    let before = store.last_event_sequence().unwrap();
    ledger.assert_at_most_once(&store);
    ledger.assert_replays(&mut store);
    assert_eq!(before, store.last_event_sequence().unwrap());
    for request in unsent {
        assert!(store.replay_command(&request).unwrap().is_none());
    }
    let durable: Vec<_> = requests
        .iter()
        .map(|r| store.replay_command(r).unwrap())
        .collect();
    let written = requests
        .iter()
        .zip(&durable)
        .filter(|(r, receipt)| r.command.name() == kind && receipt.is_some())
        .count();
    assert_eq!(written, hit as usize - usize::from(side == "before"));
    drop(store);
    let mut restarted = daemon(&dirs, None);
    restarted.ready().await;
    let mut restored = client(&dirs).await;
    assert_eq!(cursor(&mut restored).await, before);
    for (request, saved) in requests.iter().zip(durable) {
        let action = ClientAction::Execute(Box::new(request.clone()));
        let start = cursor(&mut restored).await;
        let first = receipt(&mut restored, action.clone()).await;
        let end = cursor(&mut restored).await;
        if let Some(saved) = saved {
            assert!(first == saved);
            assert_eq!(end, start);
        } else {
            assert_eq!(first.first_event, start + 1);
            assert_eq!(first.last_event, end);
        }
        if let Some(ack) = replies.get(&request.id) {
            assert_eq!(ack, &first);
        }
        assert_eq!(receipt(&mut restored, action).await, first);
        assert_eq!(cursor(&mut restored).await, end);
        ledger.acknowledged(&first);
    }
    restarted.sigkill();
    consistent(&db);
    let mut store = Store::open(&db).unwrap();
    ledger.assert_replays(&mut store);
    let events = store.read_events(0, 100).unwrap();
    assert_eq!(events.len() as u64, store.last_event_sequence().unwrap());
    assert!(
        events
            .iter()
            .enumerate()
            .all(|(n, event)| event.sequence == n as u64 + 1)
    );
}

#[tokio::test]
async fn acknowledged_commands_survive_sigkill_and_unacknowledged_commands_apply_once() {
    for side in ["before", "after"] {
        crash(side, "append_node", 7).await;
    }
}

#[tokio::test]
async fn journal_stays_consistent_after_sigkill_at_seeded_commit_points() {
    let count = std::env::var("QUIP_TEST_SEEDS").map_or(5, |n| n.parse::<usize>().unwrap());
    assert!(count > 0);
    for seed in 0..count {
        let choice = (seed * 17 + 3) % 48;
        let kind = ["create_session", "rename_session", "append_node"][choice % 3];
        let side = ["before", "after"][choice / 3 % 2];
        let hit = (choice / 6 + 1) as u32;
        eprintln!("seed {seed} {side} {kind} hit {hit}");
        crash(side, kind, hit).await;
    }
}
