//! Read-only preparation cannot monopolize the daemon's control loop.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use strapon_tools::native::Cancellation;
use tokio::sync::{Semaphore, oneshot};

struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// At most the admitted number of filesystem walkers may exist. A stalled
/// filesystem syscall cannot be interrupted portably; a detached read-only
/// worker retains its permit until it exits, but holds no journal ownership.
/// A dedicated thread avoids making Tokio shutdown wait for that syscall.
pub(crate) async fn readonly<T: Send + 'static>(
    admission: Arc<Semaphore>,
    cancellation: &Cancellation,
    operation: impl FnOnce(&AtomicBool) -> Result<T, String> + Send + 'static,
) -> Result<Option<T>, String> {
    let permit = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Ok(None),
        permit = admission.acquire_owned() => permit.map_err(|_| "preparation admission stopped".to_owned())?,
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = CancelOnDrop(cancelled.clone());
    let (send, receive) = oneshot::channel();
    std::thread::Builder::new()
        .name("strapon-resources".into())
        .spawn(move || {
            let _permit = permit;
            let _ = send.send(operation(&cancelled));
        })
        .map_err(|_| "could not start resource discovery worker".to_owned())?;
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Ok(None),
        result = receive => result.map_err(|_| "resource discovery worker stopped".to_owned())?.map(Some),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_waiter_does_not_release_a_running_workers_permit() {
        let admission = Arc::new(Semaphore::new(1));
        let cancellation = Cancellation::new();
        let (started, starting) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let (stopped, stopping) = oneshot::channel();
        let task = tokio::spawn({
            let (admission, token) = (admission.clone(), cancellation.clone());
            async move {
                readonly(admission, &token, move |cancelled| {
                    started.send(()).unwrap();
                    released.recv().unwrap();
                    assert!(cancelled.load(Ordering::Acquire));
                    stopped.send(()).unwrap();
                    Ok(())
                })
                .await
            }
        });
        starting.await.unwrap();
        cancellation.cancel();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap(),
            Ok(None)
        );
        assert_eq!(admission.available_permits(), 0);
        release.send(()).unwrap();
        stopping.await.unwrap();
        drop(
            tokio::time::timeout(std::time::Duration::from_secs(1), admission.acquire())
                .await
                .unwrap()
                .unwrap(),
        );
    }
}
