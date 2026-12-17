use super::*;
use crate::engine::{
    linux_managed::paired::guarded::Team,
    llama::{RouterKind, engine_lease, settled_engine_lease},
};
use quip_agent::executor::{InferenceGate, RouteTurn};
use quip_models::{CompletionRequest, OpenAiProvider, RequestMessage};
use quip_types::SessionId;
use tokio::time::{Duration, timeout};

async fn start(plan: &ManagedLlamaPlan, store: &SettingsStore, kind: RouterKind) -> Team {
    let study = plan.study(&store.load().unwrap().stamp).unwrap();
    let (fit, data) = sample(&study);
    study
        .launch(fit, data, RootDemand::new(2), kind)
        .await
        .unwrap()
}

async fn take(team: &Team) -> (OpenAiProvider, Arc<dyn InferenceGate>, Box<dyn Send>) {
    let session = SessionId::new();
    let (provider, gate) = timeout(
        Duration::from_secs(8),
        team.assign(session, false, RouteTurn::new(session, false), ROOT_WINDOW),
    )
    .await
    .unwrap()
    .unwrap();
    let lease = gate.acquire().unwrap();
    gate.pool().unwrap().prepare(session, false);
    gate.check_dispatch().await.unwrap();
    (provider, gate, lease)
}

#[tokio::test]
async fn checked_pair_loads_two_routers_and_keeps_one_lease_until_both_exit() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), budgets(99));
    let directory = plan.state_dir.join("managed-llama");
    let team = start(&plan, &store, RouterKind::Fixture).await;
    assert!(matches!(
        engine_lease(&directory),
        Err(LlamaError::PreviousEngineAlive)
    ));
    let one = take(&team).await;
    let two = take(&team).await;
    one.1.pool().unwrap().begin(128, 64).unwrap();
    let reply = one
        .0
        .complete(CompletionRequest {
            messages: vec![RequestMessage::user(
                "Marker C: 222222222. Stop after the fourth code.",
            )],
            max_output_tokens: Some(64),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(reply.text.contains("222222222"));
    one.1.pool().unwrap().end(None);
    drop(one);
    assert!(
        timeout(Duration::from_millis(75), team.shutdown())
            .await
            .is_err()
    );
    assert!(matches!(
        engine_lease(&directory),
        Err(LlamaError::PreviousEngineAlive)
    ));
    drop(two);
    timeout(Duration::from_secs(8), team.shutdown())
        .await
        .unwrap();
    drop(settled_engine_lease(&directory).await.unwrap());
}

#[tokio::test]
async fn replay_never_truncates_a_long_root_or_uses_unmeasured_evidence() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), GpuChoice::All);
    let directory = plan.state_dir.join("managed-llama");
    for (index, demand) in [
        RootDemand::new(1),
        RootDemand::new(2).at_least(262_144),
        RootDemand::new(2),
    ]
    .into_iter()
    .enumerate()
    {
        let study = plan.study(&store.load().unwrap().stamp).unwrap();
        let (fit, mut data) = sample(&study);
        if index == 2 {
            data.basis = Basis::Derived;
        }
        assert!(
            study
                .launch(fit, data, demand, RouterKind::Installed)
                .await
                .is_err()
        );
        drop(settled_engine_lease(&directory).await.unwrap());
    }
}

async fn claim(team: &Team) -> Result<(OpenAiProvider, Arc<dyn InferenceGate>), String> {
    let session = SessionId::new();
    team.assign(session, false, RouteTurn::new(session, false), ROOT_WINDOW)
        .await
}

#[tokio::test]
async fn partial_starts_remain_owned_even_when_the_request_is_cancelled() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), GpuChoice::All);
    let directory = plan.state_dir.join("managed-llama");
    let pids = Arc::new(Mutex::new(Vec::new()));
    let team = start(&plan, &store, RouterKind::FailAfterStart(pids.clone())).await;
    let mut waiting = Box::pin(claim(&team));
    tokio::select! {
        _ = &mut waiting=>panic!("no worker can pass"),
        _ = tokio::time::sleep(Duration::from_secs(8))=>panic!("fixture never launched"),
        () = async {while pids.lock().unwrap().is_empty() {tokio::time::sleep(Duration::from_millis(15)).await;}}=>{}
    }
    drop(waiting);
    assert!(matches!(
        engine_lease(&directory),
        Err(LlamaError::PreviousEngineAlive)
    ));
    timeout(Duration::from_secs(8), team.shutdown())
        .await
        .unwrap();
    drop(settled_engine_lease(&directory).await.unwrap());
    for pid in pids.lock().unwrap().iter() {
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }
}

fn stale(plan: &ManagedLlamaPlan, store: &SettingsStore, reader: &Reader, change: usize) {
    match change {
        0 => {
            let old = store.load().unwrap();
            let mut changed = old.settings;
            changed.capacity.gpus = budgets(99);
            store.update(&old.stamp, changed).unwrap();
        }
        1 => reader.0.lock().unwrap().details.as_mut().unwrap()[0].index = Some(2),
        2 => {
            linux_provision::sparse_installed_fixture(&plan.state_dir.join(ENVIRONMENTS));
        }
        3 => std::fs::remove_file(&plan.weight_files().unwrap()[1]).unwrap(),
        4 => {
            let mut health = HealthRecord::new("llama.cpp", "qwen4-abliterated", None);
            health.errors = vec![
                CapacityError {
                    at_ms: crate::now_ms(),
                    kind: CapacityErrorKind::MemoryAdmission,
                    prompt_tokens: 65_536,
                    ceiling_tokens: ROOT_WINDOW,
                };
                2
            ];
            write_health(&plan.state_dir, &health).unwrap();
        }
        _ => {
            let lock = plan.state_dir.join("managed-llama/engine.lock");
            std::fs::rename(&lock, lock.with_extension("moved")).unwrap();
            std::fs::File::create(lock).unwrap();
        }
    }
}

#[tokio::test]
async fn stale_grants_are_rejected_before_dispatch_and_the_whole_pair_is_fenced() {
    for change in 0..6 {
        let root = tempfile::tempdir().unwrap();
        let (plan, store, reader) = setup(root.path(), GpuChoice::All);
        let team = start(&plan, &store, RouterKind::Fixture).await;
        let session = SessionId::new();
        let (provider, gate) = timeout(
            Duration::from_secs(8),
            team.assign(session, false, RouteTurn::new(session, false), ROOT_WINDOW),
        )
        .await
        .unwrap()
        .unwrap();
        let lease = gate.acquire().unwrap();
        gate.pool().unwrap().prepare(session, false);
        stale(&plan, &store, &reader, change);
        assert!(gate.check_dispatch().await.is_err(), "change {change}");
        drop((lease, gate, provider));
        assert!(
            timeout(Duration::from_secs(2), claim(&team))
                .await
                .unwrap()
                .is_err()
        );
        team.shutdown().await;
    }
}

pub(super) fn generations(directory: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|path| path.join("router-args").is_file())
        .collect()
}

#[tokio::test]
async fn busy_target_retries_alongside_an_occupied_sibling_and_rechecks_a_queued_grant() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, reader) = setup(root.path(), GpuChoice::All);
    let directory = plan.state_dir.join("managed-llama");
    let team = start(&plan, &store, RouterKind::Fixture).await;
    let one = take(&team).await;
    assert_eq!(generations(&directory).len(), 1);
    {
        let mut cards = reader.0.lock().unwrap();
        cards.apps = [SECOND, FIRST]
            .map(|uuid| GpuComputeApp {
                gpu_uuid: uuid.into(),
                pid: 1024,
                used_mib: None,
            })
            .into();
        cards.free[0].free_mib = Some(2000);
    }
    let mut waiting = Box::pin(take(&team));
    assert!(
        timeout(Duration::from_millis(300), &mut waiting)
            .await
            .is_err()
    );
    assert_eq!(generations(&directory).len(), 1);
    reader.0.lock().unwrap().apps.pop();
    // Only the preferred secondary card is still occupied. Its reading
    // could never fund a second load. The first card must now take it.
    let two = waiting.await;
    assert_eq!(generations(&directory).len(), 2);
    let mut third = Box::pin(claim(&team));
    assert!(
        timeout(Duration::from_millis(60), &mut third)
            .await
            .is_err()
    );
    stale(&plan, &store, &reader, 0);
    drop(two);
    assert!(
        timeout(Duration::from_secs(3), third)
            .await
            .unwrap()
            .is_err()
    );
    drop(one);
    team.shutdown().await;
    assert!(
        generations(&directory)
            .iter()
            .all(|work| !work.join("sends").exists())
    );
}

#[tokio::test]
async fn revocation_prevents_new_sends_and_allows_the_live_answer_to_finish_once() {
    use quip_models::ModelEvent;
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), GpuChoice::All);
    let directory = plan.state_dir.join("managed-llama");
    let team = start(&plan, &store, RouterKind::Fixture).await;
    let one = take(&team).await;
    let work = generations(&directory).pop().unwrap();
    let pause = work.join("pause-stream");
    std::fs::write(&pause, b"").unwrap();
    let other = take(&team).await;
    let chat = || CompletionRequest {
        messages: vec![RequestMessage::user(
            "Marker B: 987654321. Stop after the fourth code.",
        )],
        max_output_tokens: Some(64),
        ..Default::default()
    };
    one.1.pool().unwrap().begin(128, 64).unwrap();
    let mut answer = one.0.stream(chat()).await.unwrap();
    assert!(
        matches!(answer.next_event().await.unwrap(),Some(ModelEvent::Text(text)) if text.contains("987654321"))
    );
    other.1.pool().unwrap().begin(128, 64).unwrap();
    team.revoke();
    assert!(other.0.complete(chat()).await.is_err());
    drop(other);
    assert!(
        timeout(Duration::from_millis(50), team.shutdown())
            .await
            .is_err()
    );
    std::fs::remove_file(pause).unwrap();
    let mut finished = false;
    while let Some(event) = answer.next_event().await.unwrap() {
        finished |= matches!(event, ModelEvent::Finish(_));
    }
    assert!(finished);
    one.1.pool().unwrap().end(None);
    drop((answer, one));
    timeout(Duration::from_secs(8), team.shutdown())
        .await
        .unwrap();
    drop(settled_engine_lease(&directory).await.unwrap());
    let sends = generations(&directory)
        .iter()
        .map(|dir| {
            std::fs::read_to_string(dir.join("sends"))
                .unwrap_or_default()
                .lines()
                .count()
        })
        .sum::<usize>();
    assert_eq!(sends, 1);
}

#[test]
fn automatic_pair_pins_larger_driver_index_before_measurement_regardless_of_uuid() {
    for (indexes, preferred) in [([0, 1], SECOND), ([3, 2], FIRST)] {
        let root = tempfile::tempdir().unwrap();
        let (plan, store, reader) = setup(root.path(), GpuChoice::All);
        {
            let mut cards = reader.0.lock().unwrap();
            cards.devices.reverse();
            cards.details = Some(vec![
                indexed(SECOND, indexes[1]),
                indexed(FIRST, indexes[0]),
            ]);
        }
        let study = plan.study(&store.load().unwrap().stamp).unwrap();
        let (fit, data) = sample(&study);
        assert_eq!(fit[0].device_uuid, preferred);
        let (_, checked) = study.replay(fit, &data, RootDemand::new(2)).unwrap();
        assert_eq!(checked.selection().candidate.gpu_groups()[0], [preferred]);
    }
}

fn marker() -> CompletionRequest {
    CompletionRequest {
        messages: vec![RequestMessage::user(
            "Marker B: 987654321. Stop after the fourth code.",
        )],
        max_output_tokens: Some(64),
        ..Default::default()
    }
}

#[tokio::test]
async fn revoked_worker_refuses_count_locally_while_a_lease_holds_the_listener() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), GpuChoice::All);
    let team = start(&plan, &store, RouterKind::Fixture).await;
    let (provider, gate, lease) = take(&team).await;
    let work = generations(&plan.state_dir.join("managed-llama"))
        .pop()
        .unwrap();
    let clone = provider.clone();
    gate.pool().unwrap().begin_count();
    assert_eq!(
        provider.count_tokens(&marker()).await.unwrap().input_tokens,
        8
    );
    gate.pool().unwrap().end_count(None);
    assert_eq!(
        std::fs::read_to_string(work.join("counts")).unwrap(),
        "false false\n"
    );
    team.revoke();
    let result = clone.count_tokens(&marker()).await;
    let counts = std::fs::read_to_string(work.join("counts")).unwrap();
    drop((gate, lease, provider));
    team.shutdown().await;
    assert_eq!(counts, "false false\n");
    assert_eq!(result.unwrap_err().kind, quip_models::ErrorKind::Cancelled);
    assert_eq!(
        clone.count_tokens(&marker()).await.unwrap_err().kind,
        quip_models::ErrorKind::Cancelled
    );
}

#[tokio::test]
async fn dropped_grant_stops_a_retained_provider_while_the_worker_is_still_available() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), GpuChoice::All);
    let team = start(&plan, &store, RouterKind::Fixture).await;
    let (provider, gate, lease) = take(&team).await;
    let clone = provider.clone();
    let work = generations(&plan.state_dir.join("managed-llama"))
        .pop()
        .unwrap();
    assert_eq!(
        provider.count_tokens(&marker()).await.unwrap().input_tokens,
        8
    );
    drop((lease, provider));
    let result = clone.count_tokens(&marker()).await;
    let counts = std::fs::read_to_string(work.join("counts")).unwrap();
    drop(gate);
    team.shutdown().await;
    assert_eq!(counts, "false false\n");
    assert_eq!(result.unwrap_err().kind, quip_models::ErrorKind::Cancelled);
}

#[tokio::test]
async fn private_route_protects_the_count_and_the_completion() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), GpuChoice::All);
    let team = start(&plan, &store, RouterKind::Fixture).await;
    let session = SessionId::new();
    let (provider, gate) = timeout(
        Duration::from_secs(8),
        team.assign(session, true, RouteTurn::new(session, false), ROOT_WINDOW),
    )
    .await
    .unwrap()
    .unwrap();
    let lease = gate.acquire().unwrap();
    gate.pool().unwrap().prepare(session, false);
    gate.check_dispatch().await.unwrap();
    let work = generations(&plan.state_dir.join("managed-llama"))
        .pop()
        .unwrap();
    let count = provider.count_tokens(&marker()).await.unwrap();
    assert_eq!(count.input_tokens, 8);
    gate.pool().unwrap().begin(count.input_tokens, 64).unwrap();
    assert!(
        provider
            .complete(marker())
            .await
            .unwrap()
            .text
            .contains("987654321")
    );
    gate.pool().unwrap().end(None);
    team.revoke();
    assert_eq!(
        provider.count_tokens(&marker()).await.unwrap_err().kind,
        quip_models::ErrorKind::Cancelled
    );
    assert!(
        gate.reassign_refused().is_none(),
        "a later count cannot make an answer replayable"
    );
    drop((lease, gate, provider));
    team.shutdown().await;
    for file in ["counts", "completion-flags"] {
        assert_eq!(
            std::fs::read_to_string(work.join(file)).unwrap(),
            "true true\n"
        );
    }
}

#[tokio::test]
async fn count_needs_both_an_admitted_lease_and_its_live_route() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), GpuChoice::All);
    let team = start(&plan, &store, RouterKind::Fixture).await;
    let session = SessionId::new();
    let (provider, gate) = timeout(
        Duration::from_secs(8),
        team.assign(session, false, RouteTurn::new(session, false), ROOT_WINDOW),
    )
    .await
    .unwrap()
    .unwrap();
    let work = generations(&plan.state_dir.join("managed-llama"))
        .pop()
        .unwrap();
    let denied = || async {
        assert_eq!(
            provider.count_tokens(&marker()).await.unwrap_err().kind,
            quip_models::ErrorKind::Cancelled
        );
    };
    denied().await;
    let lease = gate.acquire().unwrap();
    denied().await;
    gate.pool().unwrap().prepare(session, false);
    gate.check_dispatch().await.unwrap();
    assert_eq!(
        provider.count_tokens(&marker()).await.unwrap().input_tokens,
        8
    );
    drop(gate);
    denied().await;
    drop(lease);
    team.shutdown().await;
    assert_eq!(
        std::fs::read_to_string(work.join("counts")).unwrap(),
        "false false\n"
    );
}

#[test]
fn cancelled_final_review_never_authorizes_a_retained_provider() {
    // A subsequent blocking job acts as a barrier for the cancelled
    // review, whose inventory read continues after its waiter is dropped.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(check_cancelled_review());
}

async fn check_cancelled_review() {
    use tokio::sync::oneshot;
    let root = tempfile::tempdir().unwrap();
    let (plan, store, reader) = setup(root.path(), GpuChoice::All);
    let team = start(&plan, &store, RouterKind::Fixture).await;
    let session = SessionId::new();
    let (provider, gate) = timeout(
        Duration::from_secs(8),
        team.assign(session, false, RouteTurn::new(session, false), ROOT_WINDOW),
    )
    .await
    .unwrap()
    .unwrap();
    let lease = gate.acquire().unwrap();
    gate.pool().unwrap().prepare(session, false);
    let work = generations(&plan.state_dir.join("managed-llama"))
        .pop()
        .unwrap();
    let clone = provider.clone();
    let (entered, seen) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    *reader.1.lock().unwrap() = Some(ReadPause { entered, release });
    let mut review = gate.check_dispatch();
    tokio::select! {
        ready=seen=>ready.unwrap(),
        result=&mut review=>panic!("review returned before final inventory check: {result:?}"),
        _=tokio::time::sleep(Duration::from_secs(8))=>panic!("no final inventory check"),
    }
    let checking = clone.count_tokens(&marker()).await;
    drop(review);
    let cancelled = clone.count_tokens(&marker()).await;
    resume.send(()).unwrap();
    tokio::task::spawn_blocking(|| ()).await.unwrap();
    let completed = clone.count_tokens(&marker()).await;
    drop((lease, gate, provider));
    team.shutdown().await;
    assert!(
        !work.join("counts").exists(),
        "unexpected token count while checking or cancelled: {checking:?}, {cancelled:?}, {completed:?}"
    );
    for result in [checking, cancelled, completed] {
        assert_eq!(result.unwrap_err().kind, quip_models::ErrorKind::Cancelled);
    }
}
