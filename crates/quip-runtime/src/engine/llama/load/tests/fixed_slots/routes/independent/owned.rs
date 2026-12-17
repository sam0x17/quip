use super::*;
use crate::engine::{
    llama::{
        GpuRead, GpuSet, LinuxLayout, LlamaConfig, LlamaEngine, LlamaError, engine_lease, gpu,
        slots::group::lease::GroupLease,
        slots::group::managed::{Managed, Selection},
        tests::{device, fixture, linux::write_fixture_router},
    },
    weight_removal::Serving,
};
use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

fn config(root: &Path, index: usize) -> (LlamaConfig, GpuSet) {
    fs::create_dir(root).unwrap();
    let mut config = fixture(root);
    config.working_directory =
        crate::engine::llama::tests::directory(&root.with_extension("generation"));
    config.context_tokens = SLOT;
    config.output_tokens = 8192;
    config.idle_timeout_seconds = 0;
    write_fixture_router(&config);
    let changed = config.working_directory.join("changed-card");
    let read: GpuRead = Arc::new(move |_| {
        Ok(gpu::GpuState {
            available_ram_kib: 64 * 1024 * 1024,
            devices: vec![gpu::DeviceState {
                uuid: FIXTURE_GPUS[if changed.exists() { 1 - index } else { index }].into(),
                index: Some(index as u32),
                free_mib: 24066,
                total_mib: Some(24564),
                ..Default::default()
            }],
        })
    });
    let mut devices = device(read);
    devices.gpus[0].uuid = FIXTURE_GPUS[index].into();
    (config, devices)
}

async fn staged_keys() -> Vec<String> {
    use crate::capacity::elastic::{KvCache, Layout};
    let root = private_temp();
    let layout = LinuxLayout::new(1, Layout::Fixed, KvCache::F16).unwrap();
    let mut keys = Vec::new();
    for i in 0..2 {
        let (config, devices) = config(&root.path().join(i.to_string()), i);
        keys.push(
            config
                .prepare_inventory(Some(&devices), &[], layout)
                .await
                .unwrap()
                .primary_digest,
        );
    }
    keys
}

async fn launch(lease: &GroupLease, root: &Path, index: usize) -> LlamaEngine {
    let (config, devices) = config(root, index);
    let files = config.working_directory.clone();
    let store = Serving::acquire(config.weights.parent().unwrap()).unwrap();
    let engine = lease.launch(config, devices, store).await.unwrap();
    let mut memory = full_offload_memory();
    memory["n_ctx"] = json!(SLOT);
    memory["devices"][0]["context"] = json!(3_421_601_792_u64);
    fs::write(files.join("memory"), memory.to_string()).unwrap();
    fs::write(files.join("fixed-slot"), SLOT.to_string()).unwrap();
    fs::write(
        files.join("metrics"),
        "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n",
    )
    .unwrap();
    engine
}

fn send_count(root: &Path, member: &str) -> usize {
    fs::read_to_string(root.join(member).with_extension("generation").join("sends"))
        .unwrap_or_default()
        .lines()
        .count()
}

#[tokio::test]
async fn owned_routers_replace_cancelled_member_without_resending_or_interrupting_its_peer() {
    let root = private_temp();
    let (host, candidate) = Candidate::two_card_fixture();
    let lease = Arc::new(GroupLease::acquire(root.path()).await.unwrap());
    let digests = staged_keys().await;
    let starts = Arc::new(AtomicUsize::new(0));
    let count = starts.clone();
    let next = root.path().to_path_buf();
    let managed = Managed::start(
        Selection {
            host: &host,
            candidate: &candidate,
            pins: &CapacityPins::default(),
            cap: None,
            choice: &GpuChoice::All,
            digests: &digests,
            output: 8192,
        },
        Arc::new(|| true),
        move |index| {
            let number = count.fetch_add(1, Ordering::SeqCst);
            let lease = lease.clone();
            let path = next.clone();
            async move {
                let name = match (number, index) {
                    (0, 1) => "right",
                    (1, 0) => "left",
                    (2, 1) => return Err("temporarily unavailable".into()),
                    (3, 1) => "replaced",
                    _ => panic!("unexpected worker launch"),
                };
                Ok(launch(&lease, &path.join(name), index).await)
            }
        },
    )
    .unwrap();
    let group = &managed.group;
    assert!(group.route(request(), 262_144).await.is_err());
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    let (i, first, one, hold_one) = acquire(group).await;
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(!root.path().join("left").exists());
    let (j, second, two, hold_two) = acquire(group).await;
    let gates = group.current_gates();
    assert_eq!((i, j), (1, 0));
    one.pool().unwrap().begin(128, 64).unwrap();
    two.pool().unwrap().begin(128, 64).unwrap();
    let stream = first.stream(chat(A)).await.unwrap();
    let paused = root.path().join("left.generation/pause-stream");
    fs::write(&paused, b"").unwrap();
    let mut continuing = second.stream(chat(B)).await.unwrap();
    let Some(quip_models::ModelEvent::Text(first_delta)) = continuing.next_event().await.unwrap()
    else {
        panic!("expected an initial delta")
    };
    assert!(first_delta.contains("987654321"));
    let mut waiting = Box::pin(acquire(group));
    assert!(
        timeout(Duration::from_millis(25), &mut waiting)
            .await
            .is_err()
    );
    drop((stream, hold_one));
    let (k, third, three, hold_three) = timeout(Duration::from_secs(9), waiting).await.unwrap();
    assert_eq!(k, i);
    assert!(matches!(
        engine_lease(root.path()),
        Err(LlamaError::PreviousEngineAlive)
    ));
    assert!(gates[i].slots.exited.is_cancelled());
    assert!(!gates[j].slots.closed());
    assert_eq!(starts.load(Ordering::SeqCst), 4);
    three.pool().unwrap().begin(128, 64).unwrap();
    assert!(
        third
            .complete(chat(C))
            .await
            .unwrap()
            .text
            .contains("222222222")
    );
    three.pool().unwrap().end(None);
    drop(hold_three);
    fs::remove_file(&paused).unwrap();
    let mut finished = false;
    while let Some(event) = continuing.next_event().await.unwrap() {
        if matches!(event, quip_models::ModelEvent::Finish(_)) {
            finished = true;
        }
    }
    assert!(finished);
    drop(continuing);
    two.pool().unwrap().end(None);
    drop(hold_two);
    timeout(Duration::from_secs(15), managed.shutdown())
        .await
        .unwrap();
    assert!(gates[j].slots.exited.is_cancelled());
    assert!(engine_lease(root.path()).is_ok());
    for member in ["left", "right", "replaced"] {
        assert_eq!(send_count(root.path(), member), 1);
    }
}

#[tokio::test]
async fn two_retired_members_keep_the_waiter_until_replacement_and_reap_a_revoked_launch() {
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Notify;

    let root = private_temp();
    let (host, candidate) = Candidate::two_card_fixture();
    let lease = Arc::new(GroupLease::acquire(root.path()).await.unwrap());
    let digests = staged_keys().await;
    let approved = Arc::new(AtomicBool::new(true));
    let check = approved.clone();
    let next = root.path().to_path_buf();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let initial = [AtomicUsize::new(0), AtomicUsize::new(0)];
    let notify_start = started.clone();
    let wait = release.clone();
    let managed = Managed::start(
        Selection {
            host: &host,
            candidate: &candidate,
            pins: &CapacityPins::default(),
            cap: None,
            choice: &GpuChoice::All,
            digests: &digests,
            output: 8192,
        },
        Arc::new(move || check.load(Ordering::SeqCst)),
        move |index| {
            let lease = lease.clone();
            let first = initial[index].fetch_add(1, Ordering::SeqCst) == 0;
            let path = next.join(if first {
                format!("first-{index}")
            } else {
                format!("new-{index}")
            });
            let notify_start = notify_start.clone();
            let wait = wait.clone();
            async move {
                let engine = launch(&lease, &path, index).await;
                if !first && index == 0 {
                    notify_start.notify_one();
                    wait.notified().await;
                }
                Ok(engine)
            }
        },
    )
    .unwrap();
    let group = &managed.group;
    let first = acquire(group).await;
    let second = acquire(group).await;
    let gates = group.current_gates();
    drop((first, second));
    for gate in &gates {
        FixedPool::new(gate).unwrap().reject_for_test();
    }
    for gate in &gates {
        timeout(Duration::from_secs(6), gate.slots.exited.cancelled())
            .await
            .unwrap();
    }
    assert!(matches!(
        engine_lease(root.path()),
        Err(LlamaError::PreviousEngineAlive)
    ));
    assert!(!root.path().join("new-0").exists());
    assert!(!root.path().join("new-1").exists());
    let mut first = Box::pin(acquire(group));
    let mut second = Box::pin(group.route(
        Request {
            tokens: 512,
            ..request()
        },
        u64::from(SLOT),
    ));
    assert!(
        timeout(Duration::from_millis(15), &mut first)
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(15), &mut second)
            .await
            .is_err()
    );
    let (i, provider, gate, hold) = timeout(Duration::from_secs(10), first).await.unwrap();
    assert_eq!(i, 1);
    assert_eq!(group.queued(), 1);
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    gate.pool().unwrap().begin(128, 64).unwrap();
    approved.store(false, Ordering::SeqCst);
    release.notify_one();
    assert!(provider.complete(chat(A)).await.is_err());
    assert!(
        timeout(Duration::from_secs(5), &mut second)
            .await
            .unwrap()
            .is_err()
    );
    drop((gate, hold, second));
    timeout(Duration::from_secs(10), managed.shutdown())
        .await
        .unwrap();
    assert!(engine_lease(root.path()).is_ok());
    for name in ["new-0", "new-1"] {
        assert_eq!(send_count(root.path(), name), 0);
    }
    assert!(!root.path().join("new-0.generation/model-pid").exists());
}

#[tokio::test]
async fn first_card_failure_uses_the_other_card_and_rechecks_its_identity_before_send() {
    let root = private_temp();
    let (host, candidate) = Candidate::two_card_fixture();
    let lease = Arc::new(GroupLease::acquire(root.path()).await.unwrap());
    let digests = staged_keys().await;
    let next = root.path().to_path_buf();
    let managed = Managed::start(
        Selection {
            host: &host,
            candidate: &candidate,
            pins: &CapacityPins::default(),
            cap: None,
            choice: &GpuChoice::All,
            digests: &digests,
            output: 8192,
        },
        Arc::new(|| true),
        move |index| {
            let lease = lease.clone();
            let path = next.clone();
            async move {
                if index == 1 {
                    fs::write(path.join("failed"), b"").unwrap();
                    return Err("unavailable".into());
                }
                assert!(path.join("failed").exists());
                Ok(launch(&lease, &path.join("healthy"), index).await)
            }
        },
    )
    .unwrap();
    let (index, provider, gate, hold) = timeout(Duration::from_secs(8), acquire(&managed.group))
        .await
        .unwrap();
    assert_eq!(index, 0);
    gate.pool().unwrap().begin(128, 64).unwrap();
    fs::write(root.path().join("healthy.generation/changed-card"), b"").unwrap();
    assert!(provider.complete(chat(A)).await.is_err());
    drop((gate, hold));
    timeout(Duration::from_secs(10), managed.shutdown())
        .await
        .unwrap();
    assert!(engine_lease(root.path()).is_ok());
    assert_eq!(send_count(root.path(), "healthy"), 0);
}
