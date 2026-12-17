use super::*;
use std::task::{Context, Waker};

pub(in crate::engine) fn pair() -> Workers {
    let (host, candidate) = Candidate::two_card_fixture();
    let workers = candidate
        .gpu_groups()
        .iter()
        .zip(candidate.evaluation().domains())
        .map(|(ids, plan)| Worker {
            devices: ids.clone(),
            ledger: Ledger::new(plan.clone()).unwrap(),
        })
        .collect();
    Workers::bind(
        &host,
        &candidate,
        &CapacityPins::default(),
        None,
        &GpuChoice::All,
        workers,
    )
    .unwrap()
}

pub(in crate::engine) fn request() -> Request {
    let session = SessionId::new();
    Request {
        root: session,
        session,
        copy: 0,
        tokens: 512,
        exclusive: false,
    }
}

#[tokio::test]
async fn identical_chat_requests_retry_in_original_order_with_fresh_grants() {
    let workers = pair();
    let req = request();
    let older = workers.rank(req, ROOT_WINDOW).unwrap();
    let (_, first) = workers.wait_ranked(&older).await.unwrap();
    let earlier = older.0.order;
    let newer = workers.rank(req, ROOT_WINDOW).unwrap();
    let (_, second) = workers.wait_ranked(&newer).await.unwrap();
    let mut last = Box::pin(workers.acquire(req));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(last.as_mut().poll(&mut cx).is_pending());
    let newer = newer.requeue().unwrap();
    let older = older.requeue().unwrap();
    assert_eq!(workers.queued(), 3);
    let head = *workers.queue().waiting.values().next().unwrap();
    assert_eq!((head.rank, head.since), (earlier.rank, earlier.since));
    assert_eq!(head.request.tokens, ROOT_WINDOW);
    drop((first, second));
    let mut second_wait = Box::pin(workers.wait_ranked(&newer));
    assert!(second_wait.as_mut().poll(&mut cx).is_pending());
    assert!(last.as_mut().poll(&mut cx).is_pending());
    let (_, first) = workers.wait_ranked(&older).await.unwrap();
    assert_eq!(first.order.ticket, 1);
    assert!(last.as_mut().poll(&mut cx).is_pending());
    let (_, second) = second_wait.await.unwrap();
    assert_eq!(second.order.ticket, 1);
    assert_eq!(workers.queued(), 1);
    drop((first, second));
    assert!(last.await.is_ok());
    assert_eq!(workers.queued(), 0);
}

#[tokio::test]
async fn dropping_a_retry_removes_only_that_ticket_and_a_different_group_cannot_use_it() {
    let workers = pair();
    let other = pair();
    let req = request();
    let older = workers.rank(req, ROOT_WINDOW).unwrap();
    let (_, first) = workers.wait_ranked(&older).await.unwrap();
    let newer = workers.rank(req, ROOT_WINDOW).unwrap();
    let (_, second) = workers.wait_ranked(&newer).await.unwrap();
    let older = older.requeue().unwrap();
    let newer = newer.requeue().unwrap();
    drop((first, second));
    assert!(matches!(
        other.wait_ranked(&older).await,
        Err(Refusal::InvalidPlan)
    ));
    assert_eq!(other.queued(), 0);
    let mut waiting = Box::pin(workers.wait_ranked(&newer));
    assert!(
        waiting
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(older);
    assert_eq!(workers.queued(), 1);
    assert!(waiting.await.is_ok());
    workers.close();
    assert!(newer.requeue().is_none());
    assert_eq!(workers.queued(), 0);
}

#[tokio::test]
async fn restored_queue_counts_only_earlier_waiters_and_recounts_after_cancellation() {
    use quip_types::TurnWait;

    let workers = pair();
    let held = [
        workers.acquire(request()).await.unwrap(),
        workers.acquire(request()).await.unwrap(),
    ];
    let older = workers.rank(request(), ROOT_WINDOW).unwrap();
    let retry = workers.rank(request(), ROOT_WINDOW).unwrap();
    retry.park();
    let newer = workers.rank(request(), ROOT_WINDOW).unwrap();
    assert_eq!(newer.wait_status(), TurnWait::Queued { ahead: 1 });
    let retry = retry.requeue().unwrap();
    assert_eq!(newer.wait_status(), TurnWait::Queued { ahead: 2 });

    let (reports, mut next) = tokio::sync::mpsc::unbounded_channel();
    let mut wait = Box::pin(workers.wait(&retry.0, || {
        reports.send(retry.wait_status()).unwrap();
    }));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(wait.as_mut().poll(&mut cx).is_pending());
    assert_eq!(next.try_recv().unwrap(), TurnWait::Queued { ahead: 1 });
    drop(older);
    assert!(wait.as_mut().poll(&mut cx).is_pending());
    assert_eq!(next.try_recv().unwrap(), TurnWait::Queued { ahead: 0 });
    drop(held);
    let grant = wait.await.unwrap();
    assert_eq!(newer.wait_status(), TurnWait::Queued { ahead: 0 });
    assert!(next.try_recv().is_err());
    drop((grant, newer));
    assert_eq!(workers.queued(), 0);
}
