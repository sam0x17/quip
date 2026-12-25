//! The child's completion mail can continue the parent's current turn
//! or start a new one. Wait for both the mailbox and the run to settle.

use super::*;
use tokio::time::Instant;

async fn idle(client: &mut Client, session_id: SessionId) -> bool {
    let ServerResult::Mailbox(cursor) = client
        .request(ClientAction::GetMailbox { session_id })
        .await
        .unwrap()
    else {
        panic!("missing parent mailbox")
    };
    let ServerResult::ActiveRun(run) = client
        .request(ClientAction::GetActiveRun { session_id })
        .await
        .unwrap()
    else {
        panic!("missing parent run status")
    };
    if let Some(run) = run {
        assert!(
            matches!(run.state, RunState::Running | RunState::Waiting),
            "parent state {:?}, mail {:?}/{:?}, lost private entry {}",
            run.state,
            cursor.consumed,
            cursor.accepted,
            run.reason
                .as_deref()
                .is_some_and(|reason| reason.contains("Private entry ended")),
        );
        return false;
    }
    cursor.accepted == cursor.consumed
}

pub(super) async fn root(listener: &TcpListener, client: &mut Client, root: SessionId) {
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut replies = 0;
    loop {
        assert!(Instant::now() < deadline, "parent did not settle");
        let settled = idle(client, root).await;
        let wait = Duration::from_millis(if settled { 100 } else { 25 });
        // Only accept may time out. Always audit the entire accepted frame.
        if let Ok(socket) = timeout(wait, listener.accept()).await {
            let step = Step::read(socket.unwrap().0).await;
            assert!(
                !settled,
                "unexpected provider request after parent went idle"
            );
            assert!(!step.child, "completed child made another request");
            assert!(replies < 2, "parent kept requesting follow-ups");
            step.includes("completed its assignment");
            step.done().await;
            replies += 1;
        } else if settled {
            assert!(idle(client, root).await, "parent resumed unexpectedly");
            return;
        }
    }
}
