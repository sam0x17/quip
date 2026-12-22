use super::*;
use crate::update_queue::UpdateQueue;

async fn interrupted() -> (Fixture, PendingUpdate, Manifest, PathBuf) {
    let f = Fixture::with_platform(true, InstallationName::Quip, ServicePlatform::Systemd).await;
    let layout = &f.daemon.layout;
    let paths = &f.manager.spec.paths;
    let update = f.pending_update();
    let launcher = layout.identity.home.join("quip");
    std::os::unix::fs::symlink(&update.before.current.executable, &launcher).unwrap();
    UpdateQueue::open(paths)
        .unwrap()
        .unwrap()
        .stage_for_install(None, &ownership::hash(CANDIDATE), Some(&launcher), |_| {
            Ok(update.candidate.executable.clone())
        })
        .unwrap();
    ownership::save_update(layout, &update).unwrap();
    let live = {
        let mut state = f.daemon.state.lock().unwrap();
        state.enabled = false;
        state.daemon.take().unwrap()
    };
    let mut owner = update.before.clone();
    let ticket = ShutdownTicket::new(&live, false);
    owner.operation_before = Some(owner.current.clone());
    owner.pending = Some("committing_stop".into());
    owner.shutdown_ticket = Some(ticket.clone());
    owner.current.enabled = false;
    owner.current.inhibited = true;
    ownership::save(layout, &owner).unwrap();
    let receipt_path = paths.state.join("shutdown-receipt.json");
    let record = serde_json::json!({
        "version":1, "identity":live.identity,
        "operation":ShutdownOperation{ticket, phase:ShutdownPhase::Failed, reason:Some("model server timeout".into())}
    });
    fs::write(&receipt_path, serde_json::to_vec(&record).unwrap()).unwrap();
    fs::set_permissions(&receipt_path, fs::Permissions::from_mode(0o600)).unwrap();
    (f, update, owner, receipt_path)
}

#[tokio::test]
async fn start_restores_only_the_original_and_preserves_the_failed_receipt_and_queue() {
    let (f, update, owner, path) = interrupted().await;
    let layout = &f.daemon.layout;
    let queue = UpdateQueue::open(&f.manager.spec.paths).unwrap().unwrap();
    let approved = queue.pending_approval().unwrap().unwrap();
    let receipt = fs::read_to_string(&path).unwrap();
    let status = f.manager.start().await.unwrap();
    assert!(status.enabled && !status.inhibited);
    assert_eq!(status.manager_state, ManagerState::Running);
    assert_eq!(f.daemon.state.lock().unwrap().starts(), vec![BEFORE]);
    assert!(f.manifest() == update.before);
    assert!(ownership::read_update(layout).unwrap().is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), receipt);
    let archive = layout.directory.join(format!(
        "failed-shutdown-{}.json",
        owner.shutdown_ticket.as_ref().unwrap().operation_id
    ));
    let saved = fs::read(&archive).unwrap();
    assert_eq!(
        saved,
        serde_json::to_vec(&(approved.0, &update, &owner, &receipt)).unwrap()
    );
    assert_eq!(queue.pending_approval().unwrap(), Some(approved));
    // Replay the crash boundary after re-enabling, then after saving the owner.
    for snapshot in [&owner, &update.before] {
        f.daemon.state.lock().unwrap().daemon = None;
        ownership::save(layout, snapshot).unwrap();
        ownership::save_update(layout, &update).unwrap();
        f.manager.start().await.unwrap();
        assert_eq!(fs::read(&archive).unwrap(), saved);
        assert!(f.manifest() == update.before);
    }
}

#[tokio::test]
async fn recovery_requires_an_exact_offline_failure_before_publication() {
    let (f, update, owner, path) = interrupted().await;
    let layout = &f.daemon.layout;
    let manager = &f.manager;
    let receipt = fs::read(&path).unwrap();
    for (key, bad) in [
        ("phase", serde_json::json!("committed")),
        ("phase", serde_json::json!("stopped")),
        (
            "ticket",
            serde_json::to_value(ShutdownTicket {
                operation_id: CommandId::new(),
                ..owner.shutdown_ticket.clone().unwrap()
            })
            .unwrap(),
        ),
    ] {
        let mut record: serde_json::Value = serde_json::from_slice(&receipt).unwrap();
        record["operation"][key] = bad;
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(manager.start().await.is_err());
    }
    fs::remove_file(&path).unwrap();
    assert!(manager.start().await.is_err());
    fs::write(&path, receipt).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let guard = crate::StateGuard::acquire(&manager.spec.paths).unwrap();
    assert!(manager.start().await.is_err());
    drop(guard);
    let mut changed = owner.clone();
    changed.generation += 1;
    ownership::save(layout, &changed).unwrap();
    assert!(manager.start().await.is_err());
    ownership::save(layout, &owner).unwrap();
    let queue = UpdateQueue::open(&manager.spec.paths).unwrap().unwrap();
    let claim = queue
        .claim(|_| Ok(update.candidate.executable.clone()))
        .unwrap()
        .unwrap();
    assert!(manager.start().await.is_err());
    drop(claim);
    fs::remove_file(layout.identity.home.join("quip")).unwrap();
    assert!(manager.start().await.is_err());
    assert!(f.manifest() == owner);
    assert!(ownership::read_update(layout).unwrap().unwrap() == update);
    let state = f.daemon.state.lock().unwrap();
    assert!(state.starts().is_empty() && !state.enabled);
}

#[tokio::test]
async fn ordinary_systemd_update_never_removes_the_boot_registration() {
    let f = Fixture::with_platform(true, InstallationName::Quip, ServicePlatform::Systemd).await;
    let before = f.manifest();
    f.add_candidate();
    f.daemon.state.lock().unwrap().busy = true;
    assert!(matches!(
        f.manager.update().await,
        Err(ServiceError::Busy(_))
    ));
    assert_eq!(f.manifest(), before);
    f.daemon.state.lock().unwrap().busy = false;
    let status = f.manager.update().await.unwrap();
    assert_eq!(status.generation, before.generation + 1);
    assert!(status.enabled && !status.inhibited);
    assert!(ownership::read_update(&f.daemon.layout).unwrap().is_none());
    assert!(
        !f.daemon
            .state
            .lock()
            .unwrap()
            .actions
            .contains(&Action::Enabled(false))
    );
    f.manager.stop(false).await.unwrap();
    assert!(!f.daemon.state.lock().unwrap().enabled);
}

fn simulate_managed_process(f: &mut Fixture, exe: &Path) {
    let layout = &f.daemon.layout;
    f.manager.spec.executable = exe.to_owned();
    let mut state = f.daemon.state.lock().unwrap();
    state.enabled = true;
    state.load_unit(Some(
        fs::read_to_string(&layout.identity.registration).unwrap(),
    ));
    state.daemon = Some(LifecycleStatus {
        identity: DaemonIdentity {
            instance_id: CommandId::new(),
            pid: std::process::id(),
            state_dir: layout.identity.state.clone(),
            config_dir: layout.identity.config.clone(),
            executable: exe.to_owned(),
            service_id: Some(layout.identity.service_id.clone()),
        },
        generation: 0,
        admission_open: false,
        operation: None,
        settings: None,
        goals_paused_at_startup: 0,
        update_busy: false,
    });
}

#[tokio::test]
async fn reboot_recovers_the_registered_generation_after_a_failed_shutdown_or_interrupted_install()
{
    for step in [
        "preparing",
        "failed",
        "stopped",
        "installing",
        "published",
        "reloaded",
        "starting",
        "activated",
        "before-shutdown",
    ] {
        let (mut f, mut update, mut owner, path) = interrupted().await;
        let mut target = update.before.clone();
        owner.current.enabled = true;
        if step == "preparing" {
            owner.pending = Some("stopping".into());
            owner.current.inhibited = false;
            fs::remove_file(&path).unwrap();
        }
        if step == "before-shutdown" {
            owner = target.clone();
        }
        if !matches!(step, "preparing" | "failed") {
            owner.pending = None;
            owner.operation_before = None;
            owner.shutdown_ticket = None;
        }
        if matches!(
            step,
            "installing" | "published" | "reloaded" | "starting" | "activated"
        ) {
            owner.generation += 1;
            owner.previous = Some(update.before.current.clone());
            owner.current = update.candidate.clone();
            if matches!(step, "installing" | "published") {
                owner.pending = Some("installing".into());
            }
            if step != "installing" {
                ownership::activate_file(&f.daemon.layout, &owner.current, false).unwrap();
                target = owner.clone();
                target.pending = None;
                target.current.enabled = true;
                target.current.inhibited = false;
                if matches!(step, "starting" | "activated") {
                    owner = target.clone();
                    if step == "starting" {
                        owner.pending = Some("starting".into());
                        owner.operation_before = Some(update.candidate.clone());
                    }
                }
            }
        }
        update.boot = Some(update.boot_marker(&f.manager.spec.paths).unwrap());
        update.boot.as_mut().unwrap().boot_id = "earlier-boot".into();
        simulate_managed_process(&mut f, &target.current.executable);
        let layout = &f.daemon.layout;
        ownership::save_update(layout, &update).unwrap();
        ownership::save(layout, &owner).unwrap();
        let service_id = &layout.identity.service_id;
        f.manager.recover_after_reboot(service_id).await.unwrap();
        assert_eq!(f.manifest(), target, "{step}");
        assert!(
            verify_managed_start(
                &f.manager.spec.paths,
                service_id,
                &target.current.executable
            )
            .unwrap()
        );
        assert!(ownership::read_update(layout).unwrap().is_none());
        assert!(
            UpdateQueue::open(&f.manager.spec.paths)
                .unwrap()
                .unwrap()
                .has_pending()
                .unwrap()
        );
        // A second interruption after the owner save but before transaction
        // removal must also work, whichever registration systemd launched.
        ownership::save_update(layout, &update).unwrap();
        f.manager.recover_after_reboot(service_id).await.unwrap();
        assert_eq!(f.manifest(), target, "{step}");
        assert!(ownership::read_update(layout).unwrap().is_none());
        f.manager.recover_after_reboot(service_id).await.unwrap();
        assert!(f.daemon.state.lock().unwrap().actions.is_empty());
    }
}

#[tokio::test]
async fn same_boot_or_unverified_manager_cannot_retire_an_interrupted_update() {
    let (mut f, mut update, mut owner, _) = interrupted().await;
    simulate_managed_process(&mut f, &update.before.current.executable);
    let layout = &f.daemon.layout;
    let service_id = &layout.identity.service_id;
    update.boot = Some(update.boot_marker(&f.manager.spec.paths).unwrap());
    owner.current.enabled = true;
    ownership::save_update(layout, &update).unwrap();
    ownership::save(layout, &owner).unwrap();
    f.manager.recover_after_reboot(service_id).await.unwrap();
    assert_eq!(f.manifest(), owner);
    update.boot = Some(update.boot_marker(&f.manager.spec.paths).unwrap());
    update.boot.as_mut().unwrap().boot_id = "earlier-boot".into();
    ownership::save_update(layout, &update).unwrap();
    ownership::save(layout, &owner).unwrap();
    assert!(f.manager.recover_after_reboot("different").await.is_err());
    f.daemon.state.lock().unwrap().enabled = false;
    assert!(f.manager.recover_after_reboot(service_id).await.is_err());
    f.daemon.state.lock().unwrap().enabled = true;
    f.daemon
        .state
        .lock()
        .unwrap()
        .daemon
        .as_mut()
        .unwrap()
        .identity
        .pid += 1;
    assert!(f.manager.recover_after_reboot(service_id).await.is_err());
    assert_eq!(f.manifest(), owner);
    assert!(ownership::read_update(layout).unwrap().unwrap() == update);
}

#[tokio::test]
async fn a_failed_publication_can_restore_a_still_enabled_predecessor() {
    let (f, mut update, _, _) = interrupted().await;
    let layout = &f.daemon.layout;
    let mut owner = update.before.clone();
    owner.current.inhibited = true;
    update.boot = Some(update.boot_marker(&f.manager.spec.paths).unwrap());
    f.daemon.state.lock().unwrap().enabled = true;
    ownership::save_update(layout, &update).unwrap();
    ownership::save(layout, &owner).unwrap();
    let error = f
        .manager
        .fail_update(
            layout,
            &mut update,
            ServiceError::Invalid("failed before publication".into()),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, ServiceError::Lifecycle(_)), "{error}");
    assert_eq!(f.manifest(), update.before);
    assert!(ownership::read_update(layout).unwrap().is_none());
    assert_eq!(f.daemon.state.lock().unwrap().starts(), vec![BEFORE]);
}

#[tokio::test]
async fn a_package_update_survives_reboot_without_a_source_queue() {
    let (mut f, mut update, mut owner, _) = interrupted().await;
    simulate_managed_process(&mut f, &update.before.current.executable);
    let layout = &f.daemon.layout;
    owner.current.enabled = true;
    update.boot = Some(update.boot_marker(&f.manager.spec.paths).unwrap());
    update.boot.as_mut().unwrap().boot_id = "earlier-boot".into();
    ownership::save_update(layout, &update).unwrap();
    ownership::save(layout, &owner).unwrap();
    fs::remove_file(f.manager.spec.paths.config.join("pending-update.json")).unwrap();
    let service_id = &layout.identity.service_id;
    assert!(f.manager.recover_after_reboot(service_id).await.is_err());
    assert_eq!(f.manifest(), owner);
    update.boot.as_mut().unwrap().approval = None;
    ownership::save_update(layout, &update).unwrap();
    ownership::save(layout, &owner).unwrap();
    f.manager.recover_after_reboot(service_id).await.unwrap();
    assert_eq!(f.manifest(), update.before);
}

#[tokio::test]
async fn a_recovered_candidate_finishes_only_its_own_launcher_after_readiness() {
    let (mut f, mut update, _, _) = interrupted().await;
    let layout = &f.daemon.layout;
    let mut owner = update.before.clone();
    owner.generation += 1;
    owner.previous = Some(owner.current);
    owner.current = update.candidate.clone();
    update.boot = Some(update.boot_marker(&f.manager.spec.paths).unwrap());
    update.boot.as_mut().unwrap().boot_id = "earlier-boot".into();
    ownership::activate_file(layout, &owner.current, false).unwrap();
    ownership::save_update(layout, &update).unwrap();
    ownership::save(layout, &owner).unwrap();
    simulate_managed_process(&mut f, &owner.current.executable);
    let layout = &f.daemon.layout;
    let launcher = layout.identity.home.join("quip");
    let queue = UpdateQueue::open(&f.manager.spec.paths).unwrap().unwrap();
    f.manager
        .finish_ready_launcher(|_, _, _| panic!("before recovery"))
        .unwrap();
    f.manager
        .recover_after_reboot(&layout.identity.service_id)
        .await
        .unwrap();
    assert_eq!(fs::read(&launcher).unwrap(), BEFORE);
    let claim = queue
        .claim(|_| Ok(owner.current.executable.clone()))
        .unwrap()
        .unwrap();
    f.manager
        .finish_ready_launcher(|_, _, _| panic!("installer still running"))
        .unwrap();
    drop(claim);
    assert!(
        f.manager
            .finish_ready_launcher(|_, _, _| Err(std::io::Error::other("interrupted")))
            .is_err()
    );
    assert!(queue.has_pending().unwrap());
    f.manager
        .finish_ready_launcher(|path, target, _| {
            assert_eq!(path, launcher);
            assert_eq!(target, owner.current.executable);
            let tmp = path.with_extension("staged");
            std::os::unix::fs::symlink(target, &tmp)?;
            fs::rename(tmp, path)
        })
        .unwrap();
    assert_eq!(fs::read(&launcher).unwrap(), CANDIDATE);
    assert!(!queue.has_pending().unwrap());
    f.manager
        .finish_ready_launcher(|_, _, _| panic!("already published"))
        .unwrap();
}

#[tokio::test]
async fn retry_after_restoring_a_boot_enabled_owner_verifies_the_saved_marker() {
    let (f, mut update, mut owner, _) = interrupted().await;
    let layout = &f.daemon.layout;
    update.boot = Some(update.boot_marker(&f.manager.spec.paths).unwrap());
    owner.current.enabled = true;
    f.daemon.state.lock().unwrap().enabled = true;
    ownership::save_update(layout, &update).unwrap();
    ownership::save(layout, &owner).unwrap();
    f.manager.start().await.unwrap();
    assert_eq!(f.manifest(), update.before);
    f.daemon.state.lock().unwrap().daemon = None;
    ownership::save_update(layout, &update).unwrap();
    f.manager.start().await.unwrap();
    assert_eq!(f.manifest(), update.before);
    assert!(ownership::read_update(layout).unwrap().is_none());
}

#[tokio::test]
async fn a_stalled_activation_keeps_boot_enabled_and_a_retry_uses_the_current_boot() {
    let mut f =
        Fixture::with_platform(true, InstallationName::Quip, ServicePlatform::Systemd).await;
    f.add_candidate();
    {
        let mut state = f.daemon.state.lock().unwrap();
        state.fail_candidate = true;
        state.stalled_activation = true;
    }
    let error = f.manager.update().await.unwrap_err();
    assert!(error.to_string().contains("still enabled"), "{error}");
    let layout = &f.daemon.layout;
    let mut update = ownership::read_update(layout).unwrap().unwrap();
    assert_eq!(update.phase, Phase::Applying);
    let owner = f.manifest();
    assert_eq!(owner.pending.as_deref(), Some("starting"));
    assert!(owner.current.enabled && !owner.current.inhibited);
    assert!(f.daemon.state.lock().unwrap().enabled);
    // A second invocation wins the lock after reboot, before the
    // systemd-managed process has had a chance to recover the operation.
    update.boot.as_mut().unwrap().boot_id = "previous".into();
    ownership::save_update(layout, &update).unwrap();
    f.manager.update().await.unwrap_err();
    let retry = ownership::read_update(layout).unwrap().unwrap();
    assert_eq!(
        retry.boot.unwrap().boot_id,
        quip_tools::process::current_boot().unwrap()
    );
    // If the machine reboots again the registered generation can recover.
    ownership::save_update(layout, &update).unwrap();
    f.daemon.state.lock().unwrap().stalled_activation = false;
    simulate_managed_process(&mut f, &owner.current.executable);
    f.manager
        .recover_after_reboot(&f.daemon.layout.identity.service_id)
        .await
        .unwrap();
    assert!(f.manifest().pending.is_none());
    assert!(ownership::read_update(&f.daemon.layout).unwrap().is_none());
}

#[tokio::test]
async fn a_retry_cannot_admit_the_candidate_after_the_rollback_decision() {
    let f = Fixture::with_platform(true, InstallationName::Quip, ServicePlatform::Systemd).await;
    let before = f.manifest();
    f.add_candidate();
    {
        let mut state = f.daemon.state.lock().unwrap();
        state.fail_candidate = true;
        state.stalled_activation = true;
    }
    assert!(f.manager.update().await.is_err());
    let owner = f.manifest();
    let layout = &f.daemon.layout;
    let paths = &f.manager.spec.paths;
    let allowed = || {
        verify_managed_start(paths, &owner.identity.service_id, &owner.current.executable).unwrap()
    };
    assert!(allowed());
    let mut update = ownership::read_update(layout).unwrap().unwrap();
    assert_eq!(update.phase, Phase::Applying);
    // A retry that acquired the state first must stay on the forward path.
    f.daemon.state.lock().unwrap().stalled_activation = false;
    let lease = crate::StateGuard::acquire(paths).unwrap();
    // Readiness can clear "starting" in memory before an owner save fails.
    // The persisted candidate must still be protected by the state lock.
    let error = f
        .manager
        .fail_update(
            layout,
            &mut update,
            ServiceError::Invalid("failed to save readiness".into()),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("still enabled"), "{error}");
    assert_eq!(
        ownership::read_update(layout).unwrap().unwrap().phase,
        Phase::Applying
    );
    assert!(allowed());
    drop(lease);

    // Simulate a crash between deciding to restore and recording inhibition.
    update.phase = Phase::Restoring;
    ownership::save_update(layout, &update).unwrap();
    f.daemon.state.lock().unwrap().fail_candidate = false;
    assert!(!allowed());
    let error = f.manager.update().await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("previous service generation restored"),
        "{error}"
    );
    assert_eq!(f.manifest(), before);
    assert!(
        verify_managed_start(
            paths,
            &owner.identity.service_id,
            &before.current.executable
        )
        .unwrap()
    );
}

#[tokio::test]
async fn automatic_restart_after_failed_activation_settles_before_rollback() {
    for interrupted in [false, true] {
        let f =
            Fixture::with_platform(true, InstallationName::Quip, ServicePlatform::Systemd).await;
        let before = f.manifest();
        f.add_candidate();
        {
            let mut state = f.daemon.state.lock().unwrap();
            state.fail_candidate = true;
            state.retry_failed_candidate = true;
            state.stalled_activation = interrupted;
        }
        if interrupted {
            // The old installer saw a PID. A later retry sees only systemd's
            // timer. Its read-only preflight must not block the repair.
            assert!(f.manager.update().await.is_err());
            let pending = f.manifest();
            assert!(pending.current.enabled && !pending.current.inhibited);
            assert!(f.manager.status().await.is_err());
            f.daemon.state.lock().unwrap().stalled_activation = false;
            let status = f.manager.status().await.unwrap();
            assert_eq!(status.manager_state, ManagerState::Restarting);
            assert_eq!(status.pending.as_deref(), Some("starting"));
            assert_eq!(f.manifest(), pending);
        }
        let error = f.manager.update().await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("previous generation was restored"),
            "{error}"
        );
        assert_eq!(f.manifest(), before);
        assert!(ownership::read_update(&f.daemon.layout).unwrap().is_none());
        let status = f.manager.status().await.unwrap();
        assert!(status.enabled && !status.inhibited);
        assert_eq!(status.daemon.unwrap().executable, before.current.executable);
        let state = f.daemon.state.lock().unwrap();
        assert!(!state.retry_delay);
        assert_eq!(
            state
                .actions
                .iter()
                .filter(|a| matches!(a, Action::Start(_)))
                .count(),
            2
        );
    }
}

#[tokio::test]
async fn older_daemons_can_read_the_update_during_startup_and_rollback() {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Legacy {
        version: u32,
        before: Manifest,
        candidate: Registration,
        restart: bool,
        phase: Phase,
    }
    let (f, mut update, _, _) = interrupted().await;
    update.boot = Some(update.boot_marker(&f.manager.spec.paths).unwrap());
    for phase in [Phase::Applying, Phase::Restoring] {
        update.phase = phase;
        let bytes = serde_json::to_vec(&update).unwrap();
        let legacy: Legacy = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(legacy.version, update.version);
        assert_eq!(legacy.before, update.before);
        assert_eq!(legacy.candidate, update.candidate);
        assert_eq!(legacy.restart, update.restart);
        assert_eq!(legacy.phase, update.phase);
        assert!(serde_json::from_slice::<PendingUpdate>(&bytes).unwrap() == update);
    }
}
