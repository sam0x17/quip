use super::*;
use crate::engine::llama::slots::group::{DispatchError, Handoff, Registration};
use quip_agent::executor::RouteTurn;

fn register(group: &Group, session: SessionId) -> Registration {
    group
        .register(
            session,
            false,
            RouteTurn::new(session, false),
            u64::from(SLOT),
        )
        .unwrap()
}

#[tokio::test]
async fn a_queued_request_needs_an_explicit_handoff_to_the_same_model() {
    let (old, _servers) = pair().await;
    let mut request = register(&old, SessionId::new());
    let handoff: Handoff = old.handoff().unwrap();
    assert!(old.handed_off());
    assert!(matches!(
        old.assign_registered(&mut request).await,
        Err(DispatchError::Replaced)
    ));
    let (mut next, _fresh) = pair().await;
    let (unrelated, _held) = pair().await;
    let mut foreign = register(&unrelated, SessionId::new());
    assert!(matches!(
        old.assign_registered(&mut foreign).await,
        Err(DispatchError::Blocked(_))
    ));
    drop(foreign);
    assert!(matches!(
        next.assign_registered(&mut request).await,
        Err(DispatchError::Blocked(_))
    ));
    next.model = "other-model".into();
    assert!(next.adopt(handoff).is_err());
    assert!(matches!(
        next.assign_registered(&mut request).await,
        Err(DispatchError::Blocked(_))
    ));
    let mut other = register(&next, SessionId::new());
    next.close();
    assert!(!next.handed_off());
    assert!(next.handoff().is_none());
    assert!(matches!(
        next.assign_registered(&mut other).await,
        Err(DispatchError::Blocked(_))
    ));
    drop((request, other));
    assert_eq!(next.queued(), 0);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn refuse(
    old: &Group,
    held: &[Server],
    session: SessionId,
    turn: RouteTurn,
    prepared: bool,
) -> Box<dyn Send> {
    let mut pending = old.register(session, false, turn, u64::from(SLOT)).unwrap();
    let (provider, first) = old.assign_registered(&mut pending).await.unwrap();
    let lease = first.acquire().unwrap();
    first.pool().unwrap().prepare(session, false);
    if prepared {
        first.check_dispatch().await.unwrap();
        first.pool().unwrap().begin(128, 64).unwrap();
    }
    FixedPool::new(&held[1].3)
        .unwrap()
        .recover_on_failure(Arc::default());
    held[1].3.slots.failed_check();
    let ticket = if prepared {
        assert!(first.reassign_before_send().is_none());
        assert!(first.reassign_refused().is_none());
        assert!(provider.complete(chat(A)).await.is_err());
        first.reassign_refused()
    } else {
        assert!(first.check_dispatch().await.is_err());
        first.reassign_before_send()
    }
    .unwrap();
    assert!(first.reassign_before_send().is_none());
    assert!(first.reassign_refused().is_none());
    drop((lease, first));
    ticket
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn a_refusal_survives_a_cancelled_wait_and_group_handoff_for_one_fresh_dispatch() {
    for prepared in [false, true] {
        let (old, held) = pair().await;
        let session = SessionId::new();
        let turn = RouteTurn::new(session, false);
        let ticket = refuse(&old, &held, session, turn.clone(), prepared).await;
        turn.park();
        assert_eq!(old.queued(), 0);
        let (index, live, gate, lease) = acquire(&old).await;
        assert_eq!(index, 0);
        gate.pool().unwrap().begin(128, 64).unwrap();
        let mut retry = old.register(session, false, turn, u64::from(SLOT)).unwrap();
        let cancelled = register(&old, session);
        let mut later = register(&old, session);
        let mut wait = Box::pin(old.assign_registered(&mut retry));
        assert!(timeout(Duration::from_millis(20), &mut wait).await.is_err());
        drop(wait);
        assert_eq!(old.queued(), 3);
        assert!(old.handoff().is_none());
        live.complete(chat(B)).await.unwrap();
        gate.pool().unwrap().end(None);
        drop((gate, live, lease));
        let handoff = old.handoff().unwrap();
        old.close();
        drop(cancelled);
        let (next, fresh) = pair().await;
        next.adopt(handoff).unwrap();
        assert_eq!(next.queued(), 2);
        let mut recent = register(&next, session);
        let mut future = Box::pin(next.assign_registered(&mut recent));
        assert!(
            timeout(Duration::from_millis(20), &mut future)
                .await
                .is_err()
        );
        let mut second = Box::pin(next.assign_registered(&mut later));
        assert!(
            timeout(Duration::from_millis(20), &mut second)
                .await
                .is_err()
        );
        let (provider, gate) = next.assign_registered(&mut retry).await.unwrap();
        drop(ticket);
        assert!(matches!(
            next.assign_registered(&mut retry).await,
            Err(DispatchError::Blocked(_))
        ));
        let peer = timeout(Duration::from_secs(2), second)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.queued(), 1);
        assert!(next.handoff().is_none());
        let lease = gate.acquire().unwrap();
        gate.pool().unwrap().prepare(session, false);
        gate.check_dispatch().await.unwrap();
        gate.pool().unwrap().begin(128, 64).unwrap();
        provider.complete(chat(A)).await.unwrap();
        gate.pool().unwrap().end(None);
        assert!(gate.reassign_before_send().is_none());
        assert!(gate.reassign_refused().is_none());
        drop((lease, gate, peer));
        let last = timeout(Duration::from_secs(2), future)
            .await
            .unwrap()
            .unwrap();
        drop(last);
        assert_eq!(next.queued(), 0);
        held[1].0.with(|s| assert!(s.chat_markers.is_empty()));
        held[0]
            .0
            .with(|s| assert_eq!(s.chat_markers, ["987654321"]));
        fresh[1]
            .0
            .with(|s| assert_eq!(s.chat_markers, ["123456789"]));
        fresh[0].0.with(|s| assert!(s.chat_markers.is_empty()));
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn held_retry_checks_the_same_privacy_and_window_before_entering_a_successor() {
    for private in [true, false] {
        let (old, held) = pair().await;
        let session = SessionId::new();
        let turn = RouteTurn::new(session, false);
        let ticket = refuse(&old, &held, session, turn.clone(), false).await;
        let handoff = old.handoff().unwrap();
        let (next, _fresh) = pair().await;
        next.adopt(handoff).unwrap();
        assert_eq!(next.queued(), 1);
        let window = if private { SLOT } else { SLOT / 2 };
        assert!(
            next.register(session, private, turn, u64::from(window))
                .is_err()
        );
        drop(ticket);
        assert_eq!(next.queued(), 0);
    }
}

#[tokio::test]
async fn a_lost_answer_never_creates_a_retry_during_handoff() {
    let (old, held) = pair().await;
    let session = SessionId::new();
    let mut accepted = register(&old, session);
    let (provider, gate) = old.assign_registered(&mut accepted).await.unwrap();
    let lease = gate.acquire().unwrap();
    gate.pool().unwrap().prepare(session, false);
    gate.check_dispatch().await.unwrap();
    gate.pool().unwrap().begin(128, 64).unwrap();
    let stream = provider.stream(chat(A)).await.unwrap();
    let mut waiting = register(&old, session);
    assert!(old.handoff().is_none());
    drop(stream);
    assert!(gate.reassign_before_send().is_none());
    assert!(gate.reassign_refused().is_none());
    drop(lease);
    assert!(old.handoff().is_none());
    assert!(gate.reassign_before_send().is_none());
    assert!(gate.reassign_refused().is_none());
    held[1].3.slots.confirm_exit();
    let handoff = old.handoff().unwrap();
    let (next, fresh) = pair().await;
    next.adopt(handoff).unwrap();
    assert_eq!(next.queued(), 1);
    assert!(matches!(
        next.assign_registered(&mut accepted).await,
        Err(DispatchError::Blocked(_))
    ));
    drop(next.assign_registered(&mut waiting).await.unwrap());
    assert_eq!(next.queued(), 0);
    held[1]
        .0
        .with(|s| assert_eq!(s.chat_markers, ["123456789"]));
    assert!(
        fresh
            .iter()
            .all(|server| server.0.with(|s| s.chats.is_empty()))
    );
}
