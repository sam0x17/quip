//! A terminal download can install a model without going through the
//! service. Its verification receipt goes away when the user removes it.

use super::*;
use crate::models::{
    remove::{Recovery, Removal, adopt_verified},
    storage::platform_weights,
};

fn terminal_install(f: &Fixture) {
    let store = SettingsStore::open(&f.paths.config).unwrap();
    let _lock = store.lock_model_download(MODEL).unwrap();
    let path = f.destination(MODEL);
    // Substitute the platform's sparse, pinned files for the loopback
    // server's tiny files and publish a real verification receipt.
    for name in FILES {
        let file = path.join(name);
        if file.exists() {
            fs::remove_file(file).unwrap();
        }
    }
    platform_weights::sparse_verified_fixture(&f.paths.config, MODEL, &path);
    adopt_verified(&f.paths.config, MODEL);
    assert!(platform_weights::verified_model_path(&f.paths.config, MODEL, &path).is_ok());
}

async fn jobs(service: &ModelService, since: Option<u64>) -> ModelJobList {
    let ModelReply::Jobs(jobs) = list(service, since).await else {
        panic!("expected updated jobs");
    };
    jobs
}

#[tokio::test]
async fn removing_a_terminal_install_keeps_the_failure_only_as_history_after_restart() {
    for keep_files in [false, true] {
        let f = fixture().await;
        let unrelated = recorded_job(OTHER, ModelJobPhase::Paused, 1);
        write_record(&f.paths, &unrelated);
        f.hub.always(&Hub::path(MODEL, WEIGHTS), 403);
        let service = f.start(FakeDisk::free(PLENTY)).await;
        let initial = request(MODEL);
        let id = install(&service, initial.clone()).await.id;
        let failed = settled(&service, id).await;
        assert_eq!(failed.phase, ModelJobPhase::NeedsTerminal);
        let before = jobs(&service, None).await;
        assert_eq!(before.jobs, [failed.clone(), unrelated.clone()]);
        terminal_install(&f);

        let ModelReply::RemovalPreview(plan) = service
            .remove(&f.paths, MODEL, Removal::Preview, None)
            .await
            .unwrap()
        else {
            panic!("expected removal preview");
        };
        assert_eq!(jobs(&service, None).await, before);
        let action = if keep_files {
            Removal::Direct { keep_files }
        } else {
            Removal::Confirm(plan.revision)
        };
        let removed = service.remove(&f.paths, MODEL, action, None).await.unwrap();
        assert!(
            matches!(removed, ModelReply::Removed { kept_files, .. } if kept_files == keep_files)
        );
        assert!(
            platform_weights::verified_model_path(&f.paths.config, MODEL, &f.destination(MODEL))
                .is_err()
        );

        // Both status and the picker use the newest job of each model.
        let after = jobs(&service, Some(before.revision)).await.jobs;
        assert_eq!(after[0].model, MODEL);
        assert_eq!(after[0].phase, ModelJobPhase::Installed);
        assert!(after[0].next_step.is_none());
        assert_eq!(after[1..], [failed.clone(), unrelated.clone()]);
        service.shutdown().await;
        assert_eq!(
            read_jobs(&f.paths.state)
                .unwrap()
                .into_iter()
                .rev()
                .collect::<Vec<_>>(),
            after
        );

        let restarted = f.start(FakeDisk::free(0)).await;
        assert_eq!(jobs(&restarted, None).await.jobs, after);
        assert_eq!(install(&restarted, initial).await, failed);
        let next = install(&restarted, request(MODEL)).await.id;
        let fresh = settled(&restarted, next).await;
        assert_eq!(fresh.phase, ModelJobPhase::Failed);
        assert!(fresh.failure.as_ref().unwrap().resumable);
        assert_eq!(jobs(&restarted, None).await.jobs[0], fresh);
        assert_eq!(restarted.job(unrelated.id).unwrap(), unrelated);
        restarted.shutdown().await;
    }
}

#[tokio::test]
async fn a_different_or_unresolved_destination_does_not_retire_a_failure() {
    for destination in [Some("elsewhere"), None] {
        let f = fixture().await;
        let mut failed = recorded_job(MODEL, ModelJobPhase::Failed, 1);
        failed.destination = destination.map(|name| f.root.path().join(name));
        write_record(&f.paths, &failed);
        terminal_install(&f);
        let service = f.start(FakeDisk::free(PLENTY)).await;
        let before = jobs(&service, None).await;
        service
            .remove(&f.paths, MODEL, Removal::Direct { keep_files: false }, None)
            .await
            .unwrap();
        assert_eq!(jobs(&service, None).await, before);
        service.shutdown().await;
        assert_eq!(read_jobs(&f.paths.state).unwrap(), [failed]);
    }
}

#[tokio::test]
async fn a_paused_retry_still_blocks_removal_and_can_resume() {
    let f = fixture().await;
    let mut failed = recorded_job(MODEL, ModelJobPhase::NeedsTerminal, 1);
    failed.destination = Some(f.destination(MODEL));
    let paused = recorded_job(MODEL, ModelJobPhase::Paused, 2);
    write_record(&f.paths, &failed);
    write_record(&f.paths, &paused);
    terminal_install(&f);
    let service = f.start(FakeDisk::free(0)).await;
    let refusal = service
        .remove(&f.paths, MODEL, Removal::Direct { keep_files: true }, None)
        .await
        .unwrap_err();
    assert_eq!(refusal.code, ErrorCode::Busy);
    assert_eq!(jobs(&service, None).await.jobs, [paused.clone(), failed]);
    assert!(
        platform_weights::verified_model_path(&f.paths.config, MODEL, &f.destination(MODEL))
            .is_ok()
    );
    resume(&service, paused.id).await;
    assert_eq!(
        settled(&service, paused.id).await.phase,
        ModelJobPhase::Failed
    );
    service.shutdown().await;
}

#[tokio::test]
async fn a_failed_checkpoint_preserves_the_receipt_and_recovery_keeps_the_install_history() {
    use crate::engine::weight_removal::{Retirement, kept};
    use quip_types::fault::{Action, Errno, FaultPlan};
    for keep_files in [false, true] {
        let f = fixture().await;
        let path = f.destination(MODEL);
        // A clock step back must not make the old failure newest again.
        let mut failed = recorded_job(MODEL, ModelJobPhase::Failed, crate::now_ms() + 60_000);
        failed.destination = Some(path.clone());
        write_record(&f.paths, &failed);
        terminal_install(&f);
        let service = f.start(FakeDisk::free(0)).await;
        let action = Removal::Direct { keep_files };
        let before = jobs(&service, None).await;
        let store = service.0.store.as_ref().unwrap();
        store.fail_writes.store(true, Ordering::SeqCst);
        assert!(
            service
                .remove(&f.paths, MODEL, action.clone(), None)
                .await
                .is_err()
        );
        store.fail_writes.store(false, Ordering::SeqCst);
        assert_eq!(jobs(&service, None).await, before);
        assert!(platform_weights::verified_model_path(&f.paths.config, MODEL, &path).is_ok());
        assert!(
            !f.paths
                .state
                .join(crate::models::remove::notice_file(MODEL))
                .exists()
        );

        let guard = FaultPlan::new()
            .at("settings.write.after_rename", Action::Error(Errno::Eio))
            .scoped(jobs_directory(&f.paths.state))
            .install();
        assert!(
            service
                .remove(&f.paths, MODEL, action.clone(), None)
                .await
                .is_err()
        );
        assert_eq!(guard.hits("settings.write.after_rename"), 1);
        drop(guard);
        assert_eq!(read_jobs(&f.paths.state).unwrap(), [failed.clone()]);
        assert_eq!(jobs(&service, None).await, before);
        assert!(platform_weights::verified_model_path(&f.paths.config, MODEL, &path).is_ok());

        let pending = if keep_files {
            kept(MODEL, &path)
        } else {
            Retirement::pending(MODEL, &path)
        };
        let guard = FaultPlan::new()
            .at(
                &format!("settings.write.after_rename/{pending}"),
                Action::Error(Errno::Eio),
            )
            .scoped(&f.paths.config)
            .install();
        let reply = service.remove(&f.paths, MODEL, action, None).await.unwrap();
        assert!(
            matches!(reply, ModelReply::Removed { message, .. } if message.contains("could not sync"))
        );
        assert!(f.paths.config.join(&pending).exists());
        drop(guard);
        service.shutdown().await;
        Recovery::start(&f.paths).await.unwrap();
        assert!(!f.paths.config.join(&pending).exists());
        let service = f.start(FakeDisk::free(0)).await;
        let history = jobs(&service, None).await.jobs;
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].phase, ModelJobPhase::Installed);
        assert_eq!(history[1], failed);

        let fresh = install(&service, request(MODEL)).await;
        let fresh = settled(&service, fresh.id).await;
        assert_eq!(fresh.phase, ModelJobPhase::Failed);
        assert!(fresh.updated_at >= fresh.created_at);
        service.shutdown().await;
        assert_eq!(
            read_jobs(&f.paths.state).unwrap().last().unwrap().id,
            fresh.id
        );
    }
}

#[tokio::test]
async fn a_failed_final_write_cannot_resurrect_a_download_after_removal() {
    let f = fixture().await;
    let service = f.start(FakeDisk::free(PLENTY)).await;
    let store = service.0.store.as_ref().unwrap();
    let mut downloading = recorded_job(MODEL, ModelJobPhase::Downloading, 1);
    downloading.destination = Some(f.destination(MODEL));
    let id = downloading.id;
    let record = JobRecord::new(downloading.clone(), CommandId::new());
    store.save(&record).unwrap();
    service.state().jobs.push(Entry::new(record));

    store.fail_writes.store(true, Ordering::SeqCst);
    service
        .finish(
            id,
            Outcome::NeedsTerminal {
                reason: "Source unavailable.".into(),
                transient: false,
            },
            None,
        )
        .await;
    store.fail_writes.store(false, Ordering::SeqCst);
    assert_eq!(read_jobs(&f.paths.state).unwrap(), [downloading]);
    let failed = service.job(id).unwrap();
    assert_eq!(failed.phase, ModelJobPhase::NeedsTerminal);
    terminal_install(&f);
    service
        .remove(&f.paths, MODEL, Removal::Direct { keep_files: false }, None)
        .await
        .unwrap();
    service.shutdown().await;

    let records = read_jobs(&f.paths.state).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0], failed);
    assert_eq!(records[1].phase, ModelJobPhase::Installed);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_failed_default_install_is_superseded_by_the_verified_tier_before_removal() {
    let f = fixture().await;
    let path = f.destination(MODEL);
    let mut failed = recorded_job(MODEL, ModelJobPhase::Failed, 1);
    failed.destination = Some(path.clone());
    failed.name = storage::model_name(catalog_entry(MODEL).unwrap()).into();
    write_record(&f.paths, &failed);
    platform_weights::sparse_tier_fixture(&f.paths.config, MODEL, &path, "Q4_K_M");
    let verified = platform_weights::verified_weights(&f.paths.config, MODEL, &path).unwrap();
    let files = verified.tier.files;
    let service = f.start(FakeDisk::free(0)).await;
    service
        .remove(&f.paths, MODEL, Removal::Direct { keep_files: true }, None)
        .await
        .unwrap();
    let after = jobs(&service, None).await.jobs;
    assert_eq!(after[1], failed);
    assert_eq!(after[0].phase, ModelJobPhase::Installed);
    assert!(after[0].name.ends_with("(Q4_K_M)"));
    assert_eq!(
        after[0].progress.verified_bytes,
        files.weights_bytes.size + files.projector_bytes.size
    );
    service.shutdown().await;
}
