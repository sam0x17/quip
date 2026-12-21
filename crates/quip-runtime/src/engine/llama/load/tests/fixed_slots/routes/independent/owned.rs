use super::*;
use crate::capacity::host::{
    DetectedGpus, LLAMA_GPU,
    gpu::tests::{device, indexed},
};
use crate::engine::llama::{
    GpuRead, GpuSet, LinuxLayout, LlamaConfig, LlamaEngine, LlamaError, engine_lease, gpu,
    settled_engine_lease,
    slots::group::cards::Cards,
    slots::group::lease::GroupLease,
    slots::group::managed::{Managed, Selection},
    tests::{fixture, linux::write_fixture_router, listing},
};
use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

fn inventory(choice: GpuChoice) -> DetectedGpus {
    let devices = FIXTURE_GPUS
        .map(|id| device(id, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "580.95.05"))
        .to_vec();
    let details = vec![indexed(FIXTURE_GPUS[0], 0), indexed(FIXTURE_GPUS[1], 1)];
    DetectedGpus {
        selection: LLAMA_GPU.select_all(&devices, Some(&details), Default::default(), &choice),
        devices,
        details: Some(details),
        choice,
    }
}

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
    let busy = config.working_directory.join("busy-card");
    let read: GpuRead = Arc::new(move |_| {
        Ok(gpu::GpuState {
            available_ram_kib: 64 * 1024 * 1024,
            devices: vec![gpu::DeviceState {
                uuid: FIXTURE_GPUS[if changed.exists() { 1 - index } else { index }].into(),
                index: Some(index as u32),
                free_mib: 24066,
                total_mib: Some(24564),
                foreign: if busy.exists() {
                    vec![gpu::ComputeApp {
                        pid: 48_213,
                        name: Some("fixture".into()),
                        used_mib: Some(1024),
                    }]
                } else {
                    Vec::new()
                },
                ..Default::default()
            }],
        })
    });
    let fresh = inventory(GpuChoice::All);
    let (_, candidate) = Candidate::two_card_fixture();
    let cards = Cards::new(&fresh, &GpuChoice::All, candidate.gpu_groups()).unwrap();
    let (member, mut devices) = cards.device(&fresh, index).unwrap();
    // Replace only the two driver queries. Exercise the real member
    // selection, labels, CUDA visibility and budget on every restart.
    devices.read = read;
    devices.list = listing(&FIXTURE_GPUS);
    config.gpu_reading = Some(member);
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
    launch_idle(lease, root, index, 0).await
}
async fn launch_idle(lease: &GroupLease, root: &Path, index: usize, seconds: u32) -> LlamaEngine {
    let (mut config, devices) = config(root, index);
    config.idle_timeout_seconds = seconds;
    let files = config.working_directory.clone();
    let engine = lease.launch(config, devices).await.unwrap();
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
                    (2, 1) => return Err(LlamaError::GpuUnavailable.into()),
                    (3, 1) => "replaced",
                    _ => panic!("unexpected worker launch"),
                };
                Ok(launch(&lease, &path.join(name), index).await)
            }
        },
    )
    .unwrap();
    let group = &managed.group;
    let config = ExecutionConfig::llama_with_endpoint(
        EndpointConfig::new("http://127.0.0.1:1/v1/chat/completions").unwrap(),
        MODEL,
        "/fixture/quip-exec".into(),
        u64::from(SLOT),
        8192,
    )
    .unwrap();
    let routes = EngineRoutes::launched(
        ManagedInference::independent(group.clone()),
        Arc::new(GenerationCapacity::new(&config)),
    );
    assert!(
        routes
            .route_model(SessionId::new(), None, false, MODEL, Some(262_144))
            .await
            .is_none()
    );
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    let acquire = || async {
        let run = RunId::new();
        let route = route_for(&routes, SessionId::new(), Some(run)).await;
        let lease = admit(&route).await;
        let index = routes
            .requested_activity()
            .1
            .iter()
            .find(|row| row.run == run)
            .unwrap()
            .slot
            .unwrap();
        (index, route, lease)
    };
    // Each acquisition can cold-start a router on a busy host. The
    // replacement also retires a cancelled worker, fails its first
    // launch and backs off twice. Keep the deadline below the healthy
    // peer's 30-second pause so it cannot free a slot to pass the test.
    let launch_timeout = Duration::from_secs(20);
    let (i, one, hold_one) = timeout(launch_timeout, acquire()).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(!root.path().join("left").exists());
    assert_eq!(routes.agent_sequences(), 1);
    let (j, two, hold_two) = timeout(launch_timeout, acquire()).await.unwrap();
    let gates = group.current_gates();
    assert_eq!((i, j), (1, 0));
    assert_eq!(routes.agent_sequences(), 2);
    pool(&one).begin(128, 64).unwrap();
    pool(&two).begin(128, 64).unwrap();
    let stream = one.provider.stream(chat(A)).await.unwrap();
    let paused = root.path().join("left.generation/pause-stream");
    fs::write(&paused, b"").unwrap();
    let mut continuing = two.provider.stream(chat(B)).await.unwrap();
    let Some(quip_models::ModelEvent::Text(first_delta)) = continuing.next_event().await.unwrap()
    else {
        panic!("expected an initial delta")
    };
    assert!(first_delta.contains("987654321"));
    let mut waiting = Box::pin(acquire());
    assert!(
        timeout(Duration::from_millis(25), &mut waiting)
            .await
            .is_err()
    );
    assert_eq!(routes.requested_activity().0, (2, 1));
    drop((stream, hold_one, one));
    assert_eq!(routes.agent_sequences(), 1);
    let (k, three, hold_three) = timeout(launch_timeout, waiting).await.unwrap_or_else(|_| {
        panic!(
            "replacement timed out after {} launches, {} queued",
            starts.load(Ordering::SeqCst),
            group.queued()
        )
    });
    assert_eq!(k, i);
    assert_eq!(routes.agent_sequences(), 2);
    assert!(matches!(
        engine_lease(root.path()),
        Err(LlamaError::PreviousEngineAlive)
    ));
    assert!(gates[i].slots.exited.is_cancelled());
    assert!(!gates[j].slots.closed());
    assert_eq!(starts.load(Ordering::SeqCst), 4);
    pool(&three).begin(128, 64).unwrap();
    assert!(
        three
            .provider
            .complete(chat(C))
            .await
            .unwrap()
            .text
            .contains("222222222")
    );
    pool(&three).end(None);
    drop((hold_three, three));
    // A cancelled join may neither interrupt the healthy answer nor
    // abandon the worker or free the shared engine lease early.
    assert!(
        timeout(Duration::from_millis(35), managed.shutdown())
            .await
            .is_err()
    );
    assert!(!gates[j].slots.exited.is_cancelled());
    assert!(matches!(
        engine_lease(root.path()),
        Err(LlamaError::PreviousEngineAlive)
    ));
    assert_eq!(group.checked_workers(), 0);
    assert!(group.route(request(), u64::from(SLOT)).await.is_err());
    fs::remove_file(&paused).unwrap();
    let mut finished = false;
    while let Some(event) = continuing.next_event().await.unwrap() {
        if matches!(event, quip_models::ModelEvent::Finish(_)) {
            finished = true;
        }
    }
    assert!(finished);
    drop(continuing);
    pool(&two).end(None);
    drop((hold_two, two));
    assert_eq!(routes.requested_activity().0, (0, 0));
    routes.stopped();
    timeout(Duration::from_secs(15), managed.shutdown())
        .await
        .unwrap();
    assert!(gates[j].slots.exited.is_cancelled());
    drop(settled_engine_lease(root.path()).await.unwrap());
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
    // Leave the earlier approval callback returning true to prove that
    // the synchronous cutoff alone fences both the prepared send and
    // the replacement still awaiting publication.
    managed.revoke();
    assert_eq!(group.checked_workers(), 0);
    assert!(approved.load(Ordering::SeqCst));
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
    drop(settled_engine_lease(root.path()).await.unwrap());
    assert!(gates.iter().all(|gate| gate.slots.exited.is_cancelled()));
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
                    return Err(LlamaError::GpuUnavailable.into());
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
    drop(settled_engine_lease(root.path()).await.unwrap());
    assert_eq!(send_count(root.path(), "healthy"), 0);
}

#[tokio::test]
async fn a_surviving_member_holds_the_engine_lock_without_its_controller() {
    let root = private_temp();
    let lease = GroupLease::acquire(root.path()).await.unwrap();
    let mut first = launch(&lease, &root.path().join("one"), 1).await;
    let mut second = launch(&lease, &root.path().join("two"), 0).await;
    drop(lease);
    assert!(matches!(
        engine_lease(root.path()),
        Err(LlamaError::PreviousEngineAlive)
    ));
    first.stop_owned().await.unwrap();
    assert!(matches!(
        engine_lease(root.path()),
        Err(LlamaError::PreviousEngineAlive)
    ));
    second.stop_owned().await.unwrap();
    drop(settled_engine_lease(root.path()).await.unwrap());
}

#[tokio::test]
async fn failed_start_keeps_the_card_until_its_group_exits_but_releases_the_waiter() {
    use tokio::time::sleep;
    let root = private_temp();
    let (host, candidate) = Candidate::two_card_fixture();
    let lease = Arc::new(GroupLease::acquire(root.path()).await.unwrap());
    let digests = staged_keys().await;
    let next = root.path().to_path_buf();
    let starts = Arc::new(AtomicUsize::new(0));
    let count = starts.clone();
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
            let path = next.clone();
            let lease = lease.clone();
            let count = count.clone();
            async move {
                if index==0 {
                    return Ok(launch(&lease, &path.join("peer"), index).await);
                }
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    let (config, devices) = config(&path.join("startup"), index);
                    crate::test_support::write_executable(&config.executable,
                        "#!/bin/sh\necho $$ > leader\nwhile [ ! -e fail ]; do sleep 0.02; done\nexit 1\n");
                    return lease.launch(config, devices).await;
                }
                Ok(launch(&lease, &path.join("retry"), index).await)
            }
        },
    ).unwrap();
    let first = tokio::spawn({
        let group = managed.group.clone();
        async move { acquire(&group).await }
    });
    let generation = root.path().join("startup.generation");
    let leader: i32 = timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = fs::read_to_string(generation.join("leader"))
                && let Ok(pid) = text.trim().parse()
            {
                return pid;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(leader > 1);
    let mut linger = tokio::process::Command::new("/bin/cat")
        .env_clear()
        .process_group(leader)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let input = linger.stdin.take().unwrap();
    fs::write(generation.join("fail"), b"").unwrap();
    let (i, provider, gate, hold) = timeout(Duration::from_secs(8), first)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(i, 0);
    gate.pool().unwrap().begin(128, 64).unwrap();
    assert!(
        provider
            .complete(chat(A))
            .await
            .unwrap()
            .text
            .contains("123456789")
    );
    let mut second = Box::pin(acquire(&managed.group));
    assert!(
        timeout(Duration::from_millis(1500), &mut second)
            .await
            .is_err()
    );
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(linger.try_wait().unwrap().is_none());
    drop(input);
    assert!(
        timeout(Duration::from_secs(5), linger.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let peer = timeout(Duration::from_secs(10), second).await.unwrap();
    assert_eq!(peer.0, 1);
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    drop(peer);
    gate.pool().unwrap().end(None);
    drop(hold);
    timeout(Duration::from_secs(10), managed.shutdown())
        .await
        .unwrap();
    assert_eq!(send_count(root.path(), "peer"), 1);
    drop(settled_engine_lease(root.path()).await.unwrap());
}

#[tokio::test]
async fn a_busy_warm_member_releases_an_unsent_request_for_its_peer() {
    let root = private_temp();
    let (host, candidate) = Candidate::two_card_fixture();
    let lease = Arc::new(GroupLease::acquire(root.path()).await.unwrap());
    let digests = staged_keys().await;
    let next = root.path().to_path_buf();
    let starts = [AtomicUsize::new(0), AtomicUsize::new(0)];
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
            let n = starts[index].fetch_add(1, Ordering::SeqCst);
            let path = next.join(format!("member-{index}-{n}"));
            async move { Ok(launch(&lease, &path, index).await) }
        },
    )
    .unwrap();
    let group = &managed.group;
    let one = acquire(group).await;
    let two = acquire(group).await;
    assert_eq!((one.0, two.0), (1, 0));
    drop((one, two));
    let req = Request {
        tokens: 512,
        ..request()
    };
    let (i, before, gate, attempt) = group.route_ranked(req, u64::from(SLOT)).await.unwrap();
    gate.pool().unwrap().prepare(req.root, false);
    let hold = gate.acquire().unwrap();
    let busy = format!("member-{i}-0");
    fs::write(
        root.path().join(format!("{busy}.generation/busy-card")),
        b"",
    )
    .unwrap();
    assert!(
        timeout(Duration::from_secs(4), gate.check_dispatch())
            .await
            .unwrap()
            .is_err()
    );
    let retry = attempt
        .before_send()
        .expect("unsent grant on a retiring member");
    assert_eq!(group.queued(), 1);
    drop((hold, gate, before));
    assert_eq!(send_count(root.path(), &busy), 0);
    let (j, provider, gate, attempt) = timeout(Duration::from_secs(4), group.route_retry(retry))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(i, j);
    assert_eq!(group.queued(), 0);
    gate.pool().unwrap().prepare(req.root, false);
    let hold = gate.acquire().unwrap();
    gate.check_dispatch().await.unwrap();
    gate.pool().unwrap().begin(128, 64).unwrap();
    assert!(
        provider
            .complete(chat(C))
            .await
            .unwrap()
            .text
            .contains("222222222")
    );
    gate.pool().unwrap().end(None);
    assert!(attempt.refused().is_none());
    drop(hold);
    timeout(Duration::from_secs(10), managed.shutdown())
        .await
        .unwrap();
    assert_eq!(send_count(root.path(), &busy), 0);
    assert_eq!(send_count(root.path(), &format!("member-{j}-0")), 1);
    drop(settled_engine_lease(root.path()).await.unwrap());
}

#[tokio::test]
async fn idle_unload_retires_a_single_copy_and_the_next_turn_starts_one_fresh_worker() {
    let root = private_temp();
    let (host, candidate) = Candidate::two_card_fixture();
    let lease = Arc::new(GroupLease::acquire(root.path()).await.unwrap());
    let digests = staged_keys().await;
    let next = root.path().to_path_buf();
    let starts = Arc::new(AtomicUsize::new(0));
    let count = starts.clone();
    let (send, mut started) = tokio::sync::mpsc::unbounded_channel();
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
            let name = format!("idle-{}", count.fetch_add(1, Ordering::SeqCst));
            let path = next.join(name);
            let send = send.clone();
            async move {
                let engine = launch_idle(&lease, &path, index, 1).await;
                send.send(engine.gate.clone()).unwrap();
                Ok(engine)
            }
        },
    )
    .unwrap();
    for n in 0..2 {
        let (i, provider, gate, hold) = timeout(Duration::from_secs(8), acquire(&managed.group))
            .await
            .unwrap();
        assert_eq!(i, 1);
        let worker = started.recv().await.unwrap();
        gate.pool().unwrap().begin(128, 64).unwrap();
        assert!(
            provider
                .complete(chat(A))
                .await
                .unwrap()
                .text
                .contains("123456789")
        );
        gate.pool().unwrap().end(None);
        drop(hold);
        if n == 0 {
            timeout(Duration::from_secs(8), worker.slots.exited.cancelled())
                .await
                .unwrap();
            assert_eq!(
                fs::read_to_string(root.path().join("idle-0.generation/unloads")).unwrap(),
                "unload\n"
            );
            assert_eq!(starts.load(Ordering::SeqCst), 1);
            assert!(matches!(
                engine_lease(root.path()),
                Err(LlamaError::PreviousEngineAlive)
            ));
        }
    }
    timeout(Duration::from_secs(10), managed.shutdown())
        .await
        .unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert_eq!(send_count(root.path(), "idle-0"), 1);
    assert_eq!(send_count(root.path(), "idle-1"), 1);
    drop(settled_engine_lease(root.path()).await.unwrap());
}

#[tokio::test]
async fn cancelling_the_only_cold_waiter_reaps_the_router_without_loading_a_model() {
    use tokio::sync::Notify;
    let root = private_temp();
    let (host, candidate) = Candidate::two_card_fixture();
    let lease = Arc::new(GroupLease::acquire(root.path()).await.unwrap());
    let digests = staged_keys().await;
    let next = root.path().to_path_buf();
    let (send, mut started) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let signal = release.clone();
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
            let path = next.join("cancel");
            let send = send.clone();
            let signal = signal.clone();
            async move {
                let engine = launch(&lease, &path, index).await;
                send.send(engine.gate.clone()).unwrap();
                signal.notified().await;
                Ok(engine)
            }
        },
    )
    .unwrap();
    let mut queued = Box::pin(acquire(&managed.group));
    let worker = tokio::select! {
        _ = &mut queued => panic!("router published before launch"),
        started = timeout(Duration::from_secs(8),started.recv()) => started.unwrap().unwrap(),
    };
    assert_eq!(managed.group.queued(), 1);
    drop(queued);
    assert_eq!(managed.group.queued(), 0);
    release.notify_one();
    timeout(Duration::from_secs(6), worker.slots.exited.cancelled())
        .await
        .unwrap();
    timeout(Duration::from_secs(6), managed.shutdown())
        .await
        .unwrap();
    assert!(!root.path().join("cancel.generation/model-pid").exists());
    assert_eq!(send_count(root.path(), "cancel"), 0);
    drop(settled_engine_lease(root.path()).await.unwrap());
}

#[tokio::test]
async fn losing_a_router_after_the_grant_does_not_lose_the_unsent_request() {
    lost_router(false).await;
}

#[tokio::test]
async fn losing_a_router_after_preparation_keeps_the_ticket_only_on_refusal() {
    lost_router(true).await;
}

async fn lost_router(prepared: bool) {
    use rustix::process::{Pid, Signal, kill_process};
    let root = private_temp();
    let (host, candidate) = Candidate::two_card_fixture();
    let digests = staged_keys().await;
    let lease = Arc::new(GroupLease::acquire(root.path()).await.unwrap());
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
            let path = next.join(format!("router-{index}"));
            async move { Ok(launch(&lease, &path, index).await) }
        },
    )
    .unwrap();
    let group = &managed.group;
    let first = acquire(group).await;
    let second = acquire(group).await;
    drop((first, second));
    let req = Request {
        tokens: 512,
        ..request()
    };
    let (i, before, gate, attempt) = group.route_ranked(req, u64::from(SLOT)).await.unwrap();
    gate.pool().unwrap().prepare(req.root, false);
    let hold = gate.acquire().unwrap();
    if prepared {
        gate.check_dispatch().await.unwrap();
        gate.pool().unwrap().begin(128, 64).unwrap();
    }
    let failed = group.current_gates()[i].clone();
    let pid = Pid::from_raw(i32::try_from(failed.pid).unwrap()).unwrap();
    assert!((failed.owned)());
    kill_process(pid, Signal::KILL).unwrap();
    timeout(Duration::from_secs(4), async {
        while !failed.slots.closed() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let retry = if prepared {
        assert!(gate.reassign_before_send().is_none());
        assert!(gate.reassign_refused().is_none());
        assert!(before.complete(chat(C)).await.is_err());
        attempt.refused()
    } else {
        assert!(gate.check_dispatch().await.is_err());
        assert!(gate.reassign_refused().is_none());
        attempt.before_send()
    }
    .expect("a lost router must redirect its unsent grant");
    assert_eq!(group.queued(), 1);
    drop((hold, gate, before));
    assert_eq!(send_count(root.path(), &format!("router-{i}")), 0);
    let (j, provider, gate, attempt) = timeout(Duration::from_secs(4), group.route_retry(retry))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(i, j);
    assert_eq!(group.queued(), 0);
    gate.pool().unwrap().prepare(req.root, false);
    let hold = gate.acquire().unwrap();
    gate.check_dispatch().await.unwrap();
    gate.pool().unwrap().begin(128, 64).unwrap();
    let answer = provider.complete(chat(C)).await.unwrap();
    assert!(answer.text.contains("222222222"));
    assert!(gate.reassign_before_send().is_none());
    assert!(gate.reassign_refused().is_none());
    gate.pool().unwrap().end(None);
    assert!(attempt.refused().is_none());
    drop(hold);
    timeout(Duration::from_secs(10), managed.shutdown())
        .await
        .unwrap();
    assert_eq!(send_count(root.path(), &format!("router-{j}")), 1);
    drop(settled_engine_lease(root.path()).await.unwrap());
}

#[tokio::test]
async fn an_independent_router_refuses_files_outside_its_model_lock() {
    let root = private_temp();
    let lease = GroupLease::acquire(root.path()).await.unwrap();
    for member in 0..2 {
        let (config, devices) = config(&root.path().join(format!("router-{member}")), member);
        let original = if member == 0 {
            config.projector.as_ref().unwrap()
        } else {
            &config.weights
        };
        let outside = root.path().join(format!("outside-{member}.gguf"));
        fs::rename(original, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, original).unwrap();
        let work = config.working_directory.clone();
        assert!(lease.launch(config, devices).await.is_err());
        assert!(fs::symlink_metadata(work.join("weights")).is_err());
        assert!(fs::symlink_metadata(work.join("projector.gguf")).is_err());
    }
}

#[test]
fn member_selection_keeps_the_physical_limit_and_preset_through_a_fresh_read() {
    let [a, b] = FIXTURE_GPUS;
    let choice = GpuChoice::budgets([(a.into(), 95), (b.into(), 90)].into());
    let approved = inventory(choice.clone());
    let groups = vec![vec![b.to_owned()], vec![a.to_owned()]];
    let cards = Cards::new(&approved, &choice, &groups).unwrap();
    let mut fresh = inventory(choice);
    fresh.devices.reverse();
    fresh.details.as_mut().unwrap().reverse();
    let keys = cards.preset_keys(16384).unwrap();
    assert_ne!(keys[0], keys[1]);
    assert_ne!(cards.preset_keys(8192).unwrap(), keys);
    assert!(cards.preset_keys(SLOT).is_none());
    let swapped = Cards::new(
        &approved,
        &approved.choice,
        &[groups[1].clone(), groups[0].clone()],
    )
    .unwrap();
    assert_eq!(
        swapped.preset_keys(16384).unwrap(),
        [keys[1].clone(), keys[0].clone()]
    );
    for (index, id, share) in [(0, b, 90u64), (1, a, 95)] {
        let (member, set) = cards.device(&fresh, index).unwrap();
        assert_eq!(set.visible_devices(), id);
        assert_eq!(set.gpus[0].limit_mib, Some(24564 * share / 100));
        assert_eq!(member.facts().used, [id]);
        assert_eq!(member.choice.percent(id), share as u8);
        assert_eq!(member.choice.percent(&groups[1 - index][0]), 0);
        assert_eq!(
            set.gpus[0].label,
            approved.selection.used[1 - index].label()
        );
    }
}

#[test]
fn a_replacement_refuses_stale_or_ambiguous_cards_and_never_widens_the_choice() {
    let [a, b] = FIXTURE_GPUS;
    let groups = [vec![a.to_owned()], vec![b.to_owned()]];
    let approved = inventory(GpuChoice::All);
    let cards = Cards::new(&approved, &GpuChoice::All, &groups).unwrap();
    assert!(cards.member(&approved, 2).is_err());
    for choice in [
        GpuChoice::listed([b]),
        GpuChoice::budgets([(a.into(), 0), (b.into(), 95)].into()),
        GpuChoice::budgets([(a.into(), 88), (b.into(), 99)].into()),
    ] {
        let fresh = inventory(choice.clone());
        assert!(cards.member(&fresh, 0).is_err());
        assert!(cards.member(&fresh, 1).is_err());
        assert!(Cards::new(&fresh, &GpuChoice::All, &groups).is_err());
        if !choice.includes(a) {
            assert!(Cards::new(&fresh, &choice, &groups).is_err());
        }
    }
    for bad in [
        vec![vec![a.into(), b.into()]],
        vec![vec![b.into()], vec![b.into()]],
        vec![vec![a.into()], vec!["unknown".into()]],
    ] {
        assert!(Cards::new(&approved, &GpuChoice::All, &bad).is_err());
    }
    for i in 0..8 {
        let mut fresh = approved.clone();
        match i {
            0 => fresh.devices[0].driver = Some("595.91.07".into()),
            1 => fresh.devices[1].memory_total_mib = None,
            2 => fresh.details = None,
            3 => fresh.details.as_mut().unwrap()[0].index = Some(1),
            4 => fresh.devices[0].uuid = b.to_uppercase(),
            5 => fresh.details.as_mut().unwrap()[0].mig_enabled = Some(true),
            6 => fresh.devices.push(fresh.devices[1].clone()),
            _ => fresh.details.as_mut().unwrap()[0].index = Some(3),
        }
        // Even a stale cached selection cannot authorize new facts.
        assert!(cards.member(&fresh, 0).is_err());
        fresh.selection = LLAMA_GPU.select_all(
            &fresh.devices,
            fresh.details.as_deref(),
            Default::default(),
            &fresh.choice,
        );
        assert!(cards.member(&fresh, 1).is_err());
    }
}

async fn managed_routes(root: &Path) -> (Managed, EngineRoutes) {
    let (host, candidate) = Candidate::two_card_fixture();
    let lease = Arc::new(GroupLease::acquire(root).await.unwrap());
    let next = root.to_path_buf();
    let managed = Managed::start(
        Selection {
            host: &host,
            candidate: &candidate,
            pins: &CapacityPins::default(),
            cap: None,
            choice: &GpuChoice::All,
            digests: &staged_keys().await,
            output: 8192,
        },
        Arc::new(|| true),
        move |index| {
            let lease = lease.clone();
            let path = next.join(format!("worker-{index}"));
            async move { Ok(launch(&lease, &path, index).await) }
        },
    )
    .unwrap();
    let config = ExecutionConfig::llama_with_endpoint(
        EndpointConfig::new("http://127.0.0.1:1/v1/chat/completions").unwrap(),
        MODEL,
        "/fixture/quip-exec".into(),
        u64::from(SLOT),
        8192,
    )
    .unwrap();
    let routes = EngineRoutes::launched(
        ManagedInference::independent(managed.group.clone()),
        Arc::new(GenerationCapacity::new(&config)),
    );
    (managed, routes)
}

#[derive(Clone, Copy, Debug)]
enum Fence {
    DropLease,
    Revoke,
    LowerWindow,
}

async fn refused_count(ordered: bool, fence: Fence) {
    use crate::capacity::{
        AppliedCapacity, CAPACITY_RECORD_SCHEMA_VERSION, health::CapacityErrorKind,
    };
    let root = private_temp();
    let (managed, routes) = managed_routes(root.path()).await;
    if ordered {
        routes.enable_dispatch_order();
    }
    routes.health().launched(
        &AppliedCapacity {
            schema_version: CAPACITY_RECORD_SCHEMA_VERSION,
            applied_at_ms: crate::now_ms(),
            backend: "llama.cpp".into(),
            model: MODEL.into(),
            receipt_digest: None,
            worker: None,
            context_tokens: u64::from(SLOT),
            instances: 2,
            automatic: true,
            reason: "fixture".into(),
            gpus: vec![],
            models: vec![],
        },
        None,
    );
    let session = SessionId::new();
    let route = timeout(
        Duration::from_secs(9),
        routes.route_model(session, None, true, MODEL, None),
    )
    .await
    .unwrap()
    .unwrap();
    pool(&route).prepare(session, false);
    let lease = admit(&route).await;
    let counts = root.path().join("worker-1.generation/counts");
    let clone = route.provider.clone();
    pool(&route).begin_count();
    assert_eq!(
        route
            .provider
            .count_tokens(&chat(A))
            .await
            .unwrap()
            .input_tokens,
        8
    );
    pool(&route).end_count(None);
    assert_eq!(fs::read_to_string(&counts).unwrap(), "true true\n");
    let mut held = Some(lease);
    match fence {
        Fence::DropLease => drop(held.take()),
        Fence::Revoke => managed.revoke(),
        Fence::LowerWindow => {
            for _ in 0..2 {
                routes
                    .health()
                    .capacity_error(65_536, CapacityErrorKind::MemoryAdmission, None);
            }
            assert!(routes.health().cap().unwrap() < u64::from(SLOT));
        }
    }
    let result = clone.count_tokens(&chat(A)).await;
    let sent = fs::read_to_string(&counts).unwrap();
    drop((held, route));
    routes.stopped();
    managed.shutdown().await;
    assert_eq!(sent, "true true\n", "{fence:?}, ordered {ordered}");
    assert_eq!(result.unwrap_err().kind, quip_models::ErrorKind::Cancelled);
}

#[tokio::test]
async fn controller_count_preserves_the_worker_lease_guard() {
    refused_count(false, Fence::DropLease).await;
}

#[tokio::test]
async fn controller_count_preserves_worker_revocation() {
    refused_count(false, Fence::Revoke).await;
}

#[tokio::test]
async fn ordered_controller_count_preserves_the_worker_lease_guard() {
    refused_count(true, Fence::DropLease).await;
}

#[tokio::test]
async fn ordered_controller_count_preserves_worker_revocation() {
    refused_count(true, Fence::Revoke).await;
}

#[tokio::test]
async fn both_controller_count_paths_keep_the_promised_window_check() {
    for ordered in [false, true] {
        refused_count(ordered, Fence::LowerWindow).await;
    }
}

#[tokio::test]
async fn a_gpu_change_interrupts_a_pending_check_under_the_worker_guard() {
    use quip_models::{LlamaSlot, ModelProvider};
    let root = private_temp();
    let (managed, routes) = managed_routes(root.path()).await;
    routes.enable_dispatch_order();
    let selected = route(&routes).await;
    let hold = admit(&selected).await;
    let ModelProvider::OpenAiChat(provider) = selected.provider.clone() else {
        unreachable!()
    };
    let waiting = Arc::new(tokio::sync::Notify::new());
    let signal = waiting.clone();
    let delayed = provider.with_llama_slot_dispatch(move || {
        let signal = signal.clone();
        Ok(
            LlamaSlot::new(0, 64, || panic!("unexpected send")).with_worker_check(async move {
                signal.notify_one();
                std::future::pending().await
            }),
        )
    });
    let mut pending = Box::pin(delayed.stream(chat(A)));
    tokio::select! {
        ()=waiting.notified()=>{},
        _=&mut pending=>panic!("worker must be waiting"),
        _=tokio::time::sleep(Duration::from_secs(3))=>panic!("worker check never started")
    }
    routes.tighten_dispatch_order();
    let error = timeout(Duration::from_secs(3), pending)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind, quip_models::ErrorKind::Cancelled);
    let gate = selected.gate.as_ref().unwrap();
    assert!(gate.reassign_refused().is_some());
    assert!(gate.reassign_refused().is_none());
    drop((hold, selected));
    routes.stopped();
    managed.shutdown().await;
    assert_eq!(send_count(root.path(), "worker-1"), 0);
}
