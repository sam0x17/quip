use super::*;
use crate::{RuntimePaths, StateGuard};

fn fixture() -> (tempfile::TempDir, Lifecycle, JournalHandle) {
    let directory = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(
        directory.path().join("state"),
        directory.path().join("config"),
    )
    .unwrap();
    let guard = StateGuard::acquire(&paths).unwrap();
    let lifecycle = Lifecycle::new(DaemonIdentity {
        instance_id: CommandId::new(),
        pid: std::process::id(),
        state_dir: guard.paths.state.clone(),
        config_dir: guard.paths.config.clone(),
        executable: std::env::current_exe().unwrap(),
        service_id: None,
    });
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<crate::journal::Job>(8);
    tokio::spawn(async move {
        let _guard = guard;
        let mut store = strapon_store::Store::in_memory().unwrap();
        while let Some(job) = receiver.recv().await {
            job(&mut store);
        }
    });
    (directory, lifecycle, JournalHandle(sender))
}

fn fail_after_rename(identity: &DaemonIdentity, operation: &ShutdownOperation) -> Result<()> {
    super::super::persist_receipt_with(identity, operation, |_| {
        Err(std::io::Error::other("injected directory fsync failure"))
    })
}

#[tokio::test]
async fn ordinary_stop_refuses_an_admitted_request_before_it_creates_a_run() {
    let (_directory, mut lifecycle, journal) = fixture();
    let original = lifecycle.admission.enter().unwrap();
    let ticket = ShutdownTicket::new(&lifecycle.status(), false);
    let refused = lifecycle
        .command(LifecycleCommand::Prepare { ticket }, &journal, None)
        .await
        .unwrap();
    assert_eq!(refused.operation.unwrap().phase, ShutdownPhase::Refused);
    assert!(refused.admission_open);
    assert!(lifecycle.admission.enter().is_ok());

    drop(original);
    let ticket = ShutdownTicket::new(&lifecycle.status(), false);
    let prepared = lifecycle
        .command(LifecycleCommand::Prepare { ticket }, &journal, None)
        .await
        .unwrap();
    assert_eq!(prepared.operation.unwrap().phase, ShutdownPhase::Prepared);
    assert!(!prepared.admission_open);
    assert!(lifecycle.admission.enter().is_err());
}

#[tokio::test]
async fn uncertain_commit_cannot_abort_and_exact_commit_retry_recovers() {
    let (_directory, mut lifecycle, journal) = fixture();
    let ticket = ShutdownTicket::new(&lifecycle.status(), false);
    lifecycle
        .command(
            LifecycleCommand::Prepare {
                ticket: ticket.clone(),
            },
            &journal,
            None,
        )
        .await
        .unwrap();
    lifecycle.receipt_writer = fail_after_rename;
    let status = lifecycle
        .command(
            LifecycleCommand::Commit {
                ticket: ticket.clone(),
            },
            &journal,
            None,
        )
        .await
        .unwrap();
    assert_eq!(status.operation.unwrap().phase, ShutdownPhase::Failed);
    assert!(!lifecycle.admission.is_open());
    let paths = RuntimePaths::new(
        &lifecycle.status.identity.state_dir,
        &lifecycle.status.identity.config_dir,
    )
    .unwrap();
    assert_eq!(
        super::super::read_shutdown_receipt(&paths, &ticket)
            .unwrap()
            .unwrap()
            .phase,
        ShutdownPhase::Committed
    );
    assert!(
        lifecycle
            .command(
                LifecycleCommand::Abort {
                    ticket: ticket.clone()
                },
                &journal,
                None
            )
            .await
            .is_err()
    );
    lifecycle.receipt_writer = persist_receipt;
    let status = lifecycle
        .command(LifecycleCommand::Commit { ticket }, &journal, None)
        .await
        .unwrap();
    assert_eq!(status.operation.unwrap().phase, ShutdownPhase::Committed);
    assert!(!lifecycle.admission.is_open());
}

#[tokio::test]
async fn failed_preparation_can_be_explicitly_aborted() {
    let (_directory, mut lifecycle, journal) = fixture();
    let ticket = ShutdownTicket::new(&lifecycle.status(), true);
    lifecycle.receipt_writer = fail_after_rename;
    let status = lifecycle
        .command(
            LifecycleCommand::Prepare {
                ticket: ticket.clone(),
            },
            &journal,
            None,
        )
        .await
        .unwrap();
    assert_eq!(status.operation.unwrap().phase, ShutdownPhase::Failed);
    assert!(!lifecycle.admission.is_open());
    lifecycle.receipt_writer = persist_receipt;
    let status = lifecycle
        .command(LifecycleCommand::Abort { ticket }, &journal, None)
        .await
        .unwrap();
    assert_eq!(status.operation.unwrap().phase, ShutdownPhase::Aborted);
    assert!(lifecycle.admission.is_open());
}
