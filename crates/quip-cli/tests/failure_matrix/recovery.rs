use super::{
    journal::{client, receipt},
    *,
};
use quip_store::Store;
use quip_test_support::{
    bounded::bounded,
    fault::{Action, FaultPlan, wait_reached},
    http::{Reply, WireFault},
    provider::FakeProvider,
    store_oracle::{AckLedger, consistent},
};
use quip_types::{
    ClientAction, Command, CommandRequest, CommandResult, Event, Message, NodeId, QueuedInput,
    QueuedInputKind, Role, RunId, RunState, ServerResult,
};
use std::sync::Arc;

#[tokio::test]
async fn sigkill_inside_startup_recovery_recovers_once() {
    for side in ["before", "after"] {
        let dirs = RuntimeDirs::new("recover");
        let db = dirs.state.join("journal.sqlite3");
        let blocked = Reply::sse(vec![]).with_fault(WireFault::HoldBeforeReply(Arc::default()));
        let provider = FakeProvider::start(vec![blocked]).await;
        let endpoint = provider.endpoint();
        let mut first = ProcessDaemon::spawn(
            Path::new(QUIP),
            &dirs,
            &[],
            &["--endpoint", &endpoint],
            None,
        );
        first.ready().await;
        let mut rpc = client(&dirs).await;
        let chat = new_chat(&dirs);
        let run_id = RunId::new();
        let start = CommandRequest::new(Command::BeginTurn {
            id: run_id,
            session_id: chat.id,
            branch_id: chat.active_branch,
            expected_revision: 0,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "Wait for this reply."),
            from_queue: None,
            supersede: None,
        });
        let started = receipt(&mut rpc, ClientAction::StartTurn(Box::new(start))).await;
        let CommandResult::Run(run) = started.result else {
            panic!("expected active turn")
        };
        provider.wait_for_request(1).await;

        // A queue receipt must replay even after recovery has fenced its lease.
        let queue = CommandRequest::new(Command::QueueInput {
            session_id: chat.id,
            branch_id: chat.active_branch,
            lease: run.lease(),
            input: QueuedInput {
                id: NodeId::new(),
                kind: QueuedInputKind::Steering,
                text: "later".into(),
                expanded: None,
                attachments: Vec::new(),
            },
        });
        let mut ledger = AckLedger::default();
        ledger.sent(&queue);
        let enqueue = ClientAction::Execute(Box::new(queue));
        let ack = receipt(&mut rpc, enqueue.clone()).await;
        ledger.acknowledged(&ack);
        first.sigkill();
        drop(rpc);
        assert_eq!(provider.finish().await.len(), 1);
        let original = Store::check_journal(&db).unwrap();

        let point = format!("journal.commit.{side}");
        let plan = FaultPlan::new()
            .daemon(&format!("{point}/recover.interrupted"), Action::Pause)
            .markers(dirs.path());
        let mut recovering = daemon(&dirs, Some(&plan));
        assert_eq!(
            wait_reached(dirs.path(), &point, DEFAULT).await,
            recovering.id()
        );
        recovering.sigkill();
        let interrupted = Store::check_journal(&db).unwrap();
        assert_eq!(
            interrupted.events,
            original.events + u64::from(side == "after")
        );
        assert_eq!(interrupted.receipts, original.receipts);
        let mut restored = daemon(&dirs, None);
        restored.ready().await;
        let mut rpc = client(&dirs).await;
        let ServerResult::Run(recovered) = bounded(rpc.request(ClientAction::GetRun { run_id }))
            .await
            .unwrap()
        else {
            panic!("missing recovered run")
        };
        assert_eq!(recovered.epoch, run.epoch + 1);
        assert_eq!(recovered.state, RunState::Interrupted);
        assert_eq!(recovered.reason.as_deref(), Some("daemon_interrupted"));
        assert_eq!(receipt(&mut rpc, enqueue).await, ack);
        restored.sigkill();
        consistent(&db);
        let mut store = Store::open(&db).unwrap();
        ledger.assert_replays(&mut store);
        let events = store.read_events(original.events, 100).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, Event::RunChanged(recovered));
    }
}
