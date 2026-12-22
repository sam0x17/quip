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
        let mut store = quip_store::Store::in_memory().unwrap();
        while let Some(job) = receiver.recv().await {
            job(&mut store);
        }
    });
    (directory, lifecycle, JournalHandle::new(sender))
}

fn fail_after_rename(identity: &DaemonIdentity, operation: &ShutdownOperation) -> Result<()> {
    super::super::persist_receipt_with(identity, operation, |_| {
        Err(std::io::Error::other("injected directory fsync failure"))
    })
}

#[tokio::test]
async fn busy_inspections_leave_admission_and_generation_alone() {
    let (_directory, mut lifecycle, journal) = fixture();
    let initial = lifecycle.status();
    assert!(!initial.update_busy);
    let probe = lifecycle
        .command(LifecycleCommand::Inspect, &journal, None, None, true)
        .await
        .unwrap();
    assert!(probe.update_busy);

    let pending = lifecycle.admission.enter().unwrap();
    assert!(lifecycle.inspection(None, false).update_busy);
    assert_eq!(lifecycle.status(), initial);
    drop(pending);
    assert_eq!(lifecycle.inspection(None, false), initial);

    lifecycle.admission.set_open(false);
    assert!(!lifecycle.inspection(None, true).update_busy);
}

#[tokio::test]
async fn a_service_update_can_abort_and_retry_after_an_engine_transition() {
    let (_directory, mut lifecycle, journal) = fixture();
    let status = lifecycle.status();
    let ticket = ShutdownTicket::new(&status, false);
    let prepare = LifecycleCommand::Prepare {
        ticket: ticket.clone(),
    };
    let abort = LifecycleCommand::Abort {
        ticket: ticket.clone(),
    };
    assert!(lifecycle.can_preempt(&prepare));

    let service = status.identity.config_dir.join("service");
    std::fs::create_dir_all(&service).unwrap();
    std::fs::write(service.join("update.json"), "{}").unwrap();
    assert!(!lifecycle.can_preempt(&prepare));
    assert!(!lifecycle.can_preempt(&abort));
    assert!(lifecycle.can_preempt(&LifecycleCommand::Prepare {
        ticket: ShutdownTicket::new(&status, true),
    }));

    let refused = lifecycle
        .command(prepare.clone(), &journal, None, None, true)
        .await
        .unwrap();
    assert!(refused.admission_open);
    let operation = refused.operation.unwrap();
    assert_eq!(operation.ticket, ticket);
    assert_eq!(operation.phase, ShutdownPhase::Refused);
    let aborted = lifecycle
        .command(abort, &journal, None, None, true)
        .await
        .unwrap();
    assert!(aborted.admission_open);
    assert_eq!(
        aborted.operation.as_ref().unwrap().phase,
        ShutdownPhase::Aborted
    );

    // A delayed copy of the first request cannot stop the next probe.
    std::fs::remove_file(service.join("update.json")).unwrap();
    assert!(!lifecycle.can_preempt(&prepare));
    std::fs::write(service.join("update.json"), "{}").unwrap();
    let ticket = ShutdownTicket::new(&aborted, false);
    let prepared = lifecycle
        .command(
            LifecycleCommand::Prepare { ticket },
            &journal,
            None,
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(prepared.operation.unwrap().phase, ShutdownPhase::Prepared);
}

#[tokio::test]
async fn ordinary_stop_refuses_an_admitted_request_before_it_creates_a_run() {
    let (_directory, mut lifecycle, journal) = fixture();
    let original = lifecycle.admission.enter().unwrap();
    let ticket = ShutdownTicket::new(&lifecycle.status(), false);
    let refused = lifecycle
        .command(
            LifecycleCommand::Prepare { ticket },
            &journal,
            None,
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(refused.operation.unwrap().phase, ShutdownPhase::Refused);
    assert!(refused.admission_open);
    assert!(lifecycle.admission.enter().is_ok());

    drop(original);
    let ticket = ShutdownTicket::new(&lifecycle.status(), false);
    let prepared = lifecycle
        .command(
            LifecycleCommand::Prepare { ticket },
            &journal,
            None,
            None,
            false,
        )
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
            None,
            false,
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
            None,
            false,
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
                None,
                None,
                false,
            )
            .await
            .is_err()
    );
    lifecycle.receipt_writer = persist_receipt;
    let status = lifecycle
        .command(
            LifecycleCommand::Commit { ticket },
            &journal,
            None,
            None,
            false,
        )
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
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(status.operation.unwrap().phase, ShutdownPhase::Failed);
    assert!(!lifecycle.admission.is_open());
    lifecycle.receipt_writer = persist_receipt;
    let status = lifecycle
        .command(
            LifecycleCommand::Abort { ticket },
            &journal,
            None,
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(status.operation.unwrap().phase, ShutdownPhase::Aborted);
    assert!(lifecycle.admission.is_open());
}

#[tokio::test]
async fn failure_saving_an_abort_can_be_retried_on_the_same_ticket() {
    let (_directory, mut lifecycle, journal) = fixture();
    let ticket = ShutdownTicket::new(&lifecycle.status(), false);
    let prepared = lifecycle
        .command(
            LifecycleCommand::Prepare {
                ticket: ticket.clone(),
            },
            &journal,
            None,
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(prepared.operation.unwrap().phase, ShutdownPhase::Prepared);
    lifecycle.receipt_writer = fail_after_rename;
    let abort = LifecycleCommand::Abort {
        ticket: ticket.clone(),
    };
    let failed = lifecycle
        .command(abort, &journal, None, None, false)
        .await
        .unwrap();
    assert_eq!(failed.operation.unwrap().phase, ShutdownPhase::Failed);
    assert!(!lifecycle.admission.is_open());
    lifecycle.receipt_writer = persist_receipt;
    let reopened = lifecycle
        .command(
            LifecycleCommand::Abort { ticket },
            &journal,
            None,
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(reopened.operation.unwrap().phase, ShutdownPhase::Aborted);
    assert!(reopened.admission_open && lifecycle.admission.is_open());
}

#[tokio::test]
async fn ordinary_managed_stop_gates_backend_admission_until_aborted_or_committed() {
    use crate::engine::omlx::{OmlxError, tests::start_mock};
    let (directory, mut lifecycle, journal) = fixture();
    let engine = start_mock(directory.path()).await.unwrap();
    let admission = engine.admission();
    let mut engine = crate::engine::ManagedEngine::Omlx(Box::new(engine));

    std::fs::write(directory.path().join("fixture-mode"), "waiting").unwrap();
    let ticket = ShutdownTicket::new(&lifecycle.status(), false);
    let refusal = lifecycle
        .command(
            LifecycleCommand::Prepare { ticket },
            &journal,
            None,
            Some(&mut engine),
            false,
        )
        .await
        .unwrap();
    assert_eq!(refusal.operation.unwrap().phase, ShutdownPhase::Refused);
    assert!(refusal.admission_open);
    assert!(admission.try_acquire(0).is_ok());
    std::fs::remove_file(directory.path().join("fixture-mode")).unwrap();

    let ticket = ShutdownTicket::new(&lifecycle.status(), false);
    let prepared = lifecycle
        .command(
            LifecycleCommand::Prepare {
                ticket: ticket.clone(),
            },
            &journal,
            None,
            Some(&mut engine),
            false,
        )
        .await
        .unwrap();
    assert_eq!(prepared.operation.unwrap().phase, ShutdownPhase::Prepared);
    assert!(matches!(
        admission.try_acquire(0),
        Err(OmlxError::AdmissionClosed)
    ));
    lifecycle
        .command(
            LifecycleCommand::Abort { ticket },
            &journal,
            None,
            Some(&mut engine),
            false,
        )
        .await
        .unwrap();
    assert!(admission.try_acquire(0).is_ok());

    let ticket = ShutdownTicket::new(&lifecycle.status(), false);
    lifecycle
        .command(
            LifecycleCommand::Prepare {
                ticket: ticket.clone(),
            },
            &journal,
            None,
            Some(&mut engine),
            false,
        )
        .await
        .unwrap();
    let committed = lifecycle
        .command(
            LifecycleCommand::Commit { ticket },
            &journal,
            None,
            Some(&mut engine),
            false,
        )
        .await
        .unwrap();
    assert_eq!(committed.operation.unwrap().phase, ShutdownPhase::Committed);
    let permit = lifecycle
        .take_engine_shutdown()
        .expect("backend drain guard");
    engine.stop_prepared(permit).await.unwrap();
    let crate::engine::ManagedEngine::Omlx(mut owned) = engine else {
        unreachable!()
    };
    assert!(owned.status().await.unwrap().is_none());
}

#[test]
fn a_refusal_names_a_turn_waiting_for_the_gpu() {
    let wait = "GPU has 1,100 MiB free; the 184,320-token context needs 23,968 MiB.";
    assert_eq!(active_work(Some(wait)), format!("{GPU_WAIT_REFUSAL}{wait}"));
    assert_eq!(
        active_work(None),
        "active or queued work prevents ordinary stop; use force to pause it"
    );
}
