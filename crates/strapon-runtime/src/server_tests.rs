use super::*;
use std::{future, sync::mpsc as blocking_mpsc};

#[tokio::test]
async fn cancelling_supervisor_keeps_lock_until_worker_exits() {
    let directory = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();
    let (started, ready) = oneshot::channel();
    let (release, blocked) = blocking_mpsc::channel();
    let task = tokio::spawn(serve_with_worker_start(
        paths.clone(),
        future::pending(),
        move || {
            started.send(()).unwrap();
            blocked.recv().unwrap();
        },
    ));
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();

    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(
        StateGuard::acquire(&paths).is_err(),
        "the live worker must still own the state directory"
    );

    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(guard) = StateGuard::acquire(&paths) {
                drop(guard);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the worker must release ownership after observing cancellation");
}
