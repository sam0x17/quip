use super::*;
use crate::{
    capacity::probe::{Answer, RECALL_OUTPUT_TOKENS},
    engine::{
        linux_managed::paired::survey::Interval,
        llama::{RouterKind, settled_engine_lease},
    },
};
use quip_tools::native::Cancellation;
use tokio::time::{Duration, timeout};

fn fixture(pause_at: Option<usize>) -> RouterKind {
    RouterKind::SurveyFixture {
        pause_at,
        first_text: None,
    }
}

fn interval(sent: u64, first: u64, last: u64) -> Interval {
    let counted = ROOT_WINDOW - u64::from(RECALL_OUTPUT_TOKENS);
    Interval {
        begin: Duration::from_nanos(sent - 1),
        sent: Duration::from_nanos(sent),
        first_text: Duration::from_nanos(first),
        last_text: Duration::from_nanos(last),
        end: Duration::from_nanos(sent + 110),
        answer: Answer {
            recalled: true,
            complete: true,
            prompt_tokens: Some(counted),
            counted_tokens: counted,
            output_tokens: Some(u64::from(RECALL_OUTPUT_TOKENS)),
            first_token: Some(Duration::from_nanos(5)),
            elapsed: Duration::from_nanos(100),
        },
    }
}

#[test]
fn overlapping_calls_need_a_positive_common_text_interval() {
    let early = interval(1, 6, 50);
    // Thinking starts at 25. Completion metadata arrives well after
    // the last text. Neither extends the interval of visible output.
    for first in [51, 50, 49] {
        let late = interval(20, first, 120);
        assert!(early.begin.max(late.begin) < early.end.min(late.end));
        assert_eq!(early.text_overlaps(&late), first == 49);
        assert_eq!(late.text_overlaps(&early), first == 49);
    }
    assert!(!early.text_overlaps(&interval(20, 30, 30)));
    assert!(!early.text_overlaps(&interval(20, 40, 30)));
}

#[test]
fn text_bounds_are_checked_against_the_response_clock() {
    let peer = interval(1, 6, 101);
    let mut valid = interval(20, 25, 120);
    assert!(peer.text_overlaps(&valid));
    valid.first_text -= Duration::from_nanos(1);
    assert!(!peer.text_overlaps(&valid));
    assert!(!peer.text_overlaps(&interval(20, 25, 121)));
    for fault in 0..5 {
        let mut row = interval(20, 25, 120);
        match fault {
            0 => row.answer.first_token = None,
            1 => row.answer.first_token = Some(Duration::MAX),
            2 => row.answer.elapsed = Duration::MAX,
            3 => row.begin = Duration::from_nanos(21),
            _ => row.end = Duration::from_nanos(119),
        }
        assert!(!peer.text_overlaps(&row), "fault {fault}");
    }
}

#[tokio::test]
async fn first_occupancy_and_concurrent_observations_without_a_candidate() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), budgets(99));
    let study = plan.study(&store.load().unwrap().stamp).unwrap();
    let directory = plan.state_dir.join("managed-llama");
    let seen = Arc::new(tokio::sync::Semaphore::new(0));
    let mut survey = Box::pin(study.survey(
        RouterKind::SurveyFixture {
            pause_at: Some(2),
            first_text: Some(seen.clone()),
        },
        Cancellation::default(),
    ));
    let paused = paused(&directory, &mut survey, 2).await;
    // A router writing a frame does not mean its client has read it.
    // Hold both streams until each collector has observed reply text.
    let _both = timeout(Duration::from_secs(5), seen.acquire_many(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(requests(&directory, "sends"), 4);
    for file in paused {
        std::fs::remove_file(file).unwrap();
    }
    let observations = timeout(Duration::from_secs(10), survey)
        .await
        .unwrap()
        .unwrap();
    assert!(observations.fixture);
    assert!(observations.resources.is_none());
    assert_eq!(observations.profile.instances, 2);
    assert_ne!(observations.keys[0], observations.keys[1]);
    assert_eq!(observations.free_before_bytes, [24_000 * MIB; 2]);
    for (index, id) in [SECOND, FIRST].into_iter().enumerate() {
        assert_eq!(
            observations.layout.copies[index].devices.as_ref().unwrap(),
            &[id]
        );
        assert_eq!(
            observations.loaded[index],
            observations.final_reading[index]
        );
        assert_eq!(observations.loaded[index].context, Some(3_421_601_792));
    }
    let [a, b] = &observations.together;
    assert!(a.begin.max(b.begin) < a.end.min(b.end));
    assert!(a.first_text.max(b.first_text) < a.last_text.min(b.last_text));
    for answer in observations.single.iter().chain([&a.answer, &b.answer]) {
        assert!(answer.passed());
        assert!((ROOT_WINDOW - 320..=ROOT_WINDOW - 256).contains(&answer.counted_tokens));
    }
    exited(&directory, 2).await;
    for work in guarded::generations(&directory) {
        assert_eq!(
            std::fs::read_to_string(work.join("sends")).unwrap(),
            "sent\nsent\n"
        );
        assert_eq!(
            std::fs::read_to_string(work.join("completion-flags")).unwrap(),
            "true true\ntrue true\n"
        );
        let counts = std::fs::read_to_string(work.join("counts")).unwrap();
        assert!(counts.lines().count() >= 6);
        assert!(counts.lines().all(|line| line == "true true"));
    }
}

async fn paused<T>(
    directory: &Path,
    survey: impl Future<Output = crate::Result<T>>,
    count: usize,
) -> Vec<PathBuf> {
    tokio::select! {
        result = survey => match result {
            Ok(_) => panic!("survey completed before all pauses (expected {count})"),
            Err(error) => panic!("survey failed before all pauses (expected {count}): {error}"),
        },
        ready = async {
            // A cold launch and two full-window solo requests precede
            // the concurrent streams. Give each phase its own watchdog
            // under parallel test load. Never extend a stalled phase.
            let budget = Duration::from_secs(15);
            let mut deadline = tokio::time::Instant::now() + budget;
            let mut sent = false;
            loop {
                let workers = if directory.exists() {
                    guarded::generations(directory)
                } else {
                    Vec::new()
                };
                let paused: Vec<_> = workers.iter().map(|work| work.join("pause-stream"))
                    .filter(|path| path.exists()).collect();
                if paused.len() == count { break paused; }
                if !sent && workers.iter().any(|work| work.join("sends").is_file()) {
                    sent = true;
                    deadline = tokio::time::Instant::now() + budget;
                }
                assert!(tokio::time::Instant::now() < deadline,
                    "survey setup stalled with {} workers, first send {sent}, {} of {count} pauses",
                    workers.len(), paused.len());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => ready,
    }
}

#[tokio::test]
#[should_panic(expected = "survey failed before all pauses (expected 2): injected launch error")]
async fn early_survey_failure_preserves_the_cause() {
    let root = tempfile::tempdir().unwrap();
    let error = crate::RuntimeError::State("injected launch error".into());
    let failed = std::future::ready(Err::<(), _>(error));
    let _ = paused(root.path(), failed, 2).await;
}

fn requests(directory: &Path, file: &str) -> usize {
    guarded::generations(directory)
        .iter()
        .filter_map(|path| std::fs::read_to_string(path.join(file)).ok())
        .map(|s| s.lines().count())
        .sum()
}

async fn exited(directory: &Path, count: usize) {
    drop(settled_engine_lease(directory).await.unwrap());
    workers_exited(directory, count);
}

fn workers_exited(directory: &Path, count: usize) {
    let paths = guarded::generations(directory);
    assert_eq!(paths.len(), count);
    for work in paths {
        let pid = std::fs::read_to_string(work.join("model-pid")).unwrap();
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
    }
}

#[tokio::test]
async fn rejects_mismatched_usage_after_the_first_answer_and_reaps_both() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), GpuChoice::All);
    let directory = plan.state_dir.join("managed-llama");
    let study = plan.study(&store.load().unwrap().stamp).unwrap();
    // Ordinary fixture counts whitespace but reports completion usage
    // in characters / 4. Successful recall does not excuse this mismatch.
    let err = study
        .survey(RouterKind::Fixture, Cancellation::default())
        .await
        .err()
        .unwrap();
    assert!(
        err.to_string().contains("incomplete or inconsistent"),
        "{err}"
    );
    assert_eq!(requests(&directory, "sends"), 1);
    exited(&directory, 2).await;
}

#[tokio::test]
async fn busy_cold_card_or_cancelled_survey_never_starts_a_router() {
    for busy in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (plan, store, reader) = setup(root.path(), GpuChoice::All);
        let directory = plan.state_dir.join("managed-llama");
        let study = plan.study(&store.load().unwrap().stamp).unwrap();
        let stop = Cancellation::default();
        if busy {
            reader.0.lock().unwrap().apps.push(GpuComputeApp {
                gpu_uuid: FIRST.into(),
                pid: 1024,
                used_mib: None,
            });
        } else {
            stop.cancel();
        }
        assert!(study.survey(fixture(None), stop).await.is_err());
        exited(&directory, 0).await;
    }
}

#[tokio::test]
async fn partial_launch_failure_retires_the_router_before_return() {
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), GpuChoice::All);
    let directory = plan.state_dir.join("managed-llama");
    let study = plan.study(&store.load().unwrap().stamp).unwrap();
    let pids = Arc::new(Mutex::new(Vec::new()));
    assert!(
        study
            .survey(
                RouterKind::FailAfterStart(pids.clone()),
                Cancellation::default()
            )
            .await
            .is_err()
    );
    drop(settled_engine_lease(&directory).await.unwrap());
    let held = pids.lock().unwrap();
    assert_eq!(held.len(), 1);
    assert!(!Path::new(&format!("/proc/{}", held[0])).exists());
}

#[tokio::test]
async fn abandoned_or_stale_survey_stops_both_workers_without_another_send() {
    for change in 0..3 {
        let root = tempfile::tempdir().unwrap();
        let (plan, store, reader) = setup(root.path(), GpuChoice::All);
        let directory = plan.state_dir.join("managed-llama");
        let study = plan.study(&store.load().unwrap().stamp).unwrap();
        let mut pending = Box::pin(study.survey(fixture(Some(1)), Cancellation::default()));
        let pause = paused(&directory, &mut pending, 1).await.pop().unwrap();
        let counts = requests(&directory, "counts");
        assert_eq!(guarded::generations(&directory).len(), 2);
        assert!(counts >= 3);
        if change == 0 {
            drop(pending);
            // Never release the stalled response. The owner must close it.
            assert!(pause.exists());
        } else {
            if change == 1 {
                let old = store.load().unwrap();
                let mut settings = old.settings;
                settings.capacity.gpus = budgets(99);
                store.update(&old.stamp, settings).unwrap();
            } else {
                reader.0.lock().unwrap().apps.push(GpuComputeApp {
                    gpu_uuid: FIRST.into(),
                    pid: 1024,
                    used_mib: None,
                });
            }
            std::fs::remove_file(pause).unwrap();
            assert!(
                timeout(Duration::from_secs(10), pending)
                    .await
                    .unwrap()
                    .is_err()
            );
        }
        exited(&directory, 2).await;
        assert_eq!(requests(&directory, "counts"), counts);
        assert_eq!(requests(&directory, "sends"), 1);
    }
}

#[tokio::test]
async fn a_stalled_count_or_stream_can_be_cancelled_without_releasing_the_reply() {
    for (counting, abandon) in [(true, false), (true, true), (false, false)] {
        let root = tempfile::tempdir().unwrap();
        let (plan, store, _) = setup(root.path(), GpuChoice::All);
        let directory = plan.state_dir.join("managed-llama");
        let study = plan.study(&store.load().unwrap().stamp).unwrap();
        let stop = Cancellation::default();
        let kind = if counting {
            RouterKind::StallCount
        } else {
            fixture(Some(2))
        };
        eprintln!("Survey fixture case (counting={counting}, abandon={abandon})");
        let mut pending = Box::pin(study.survey(kind, stop.clone()));
        let stalls = paused(&directory, &mut pending, if counting { 1 } else { 2 }).await;
        let sent = requests(&directory, "sends");
        assert_eq!(sent, if counting { 0 } else { 4 });
        if abandon {
            drop(pending);
        } else {
            stop.cancel();
            assert!(
                timeout(Duration::from_secs(10), pending)
                    .await
                    .unwrap()
                    .is_err()
            );
        }
        assert!(stalls.iter().all(|path| path.exists()));
        assert_eq!(sent, requests(&directory, "sends"));
        exited(&directory, 2).await;
    }
}

#[tokio::test]
async fn a_stuck_member_cannot_prevent_peer_shutdown_after_second_launch_failure() {
    use crate::engine::llama::engine_lease;
    use std::process::Stdio;
    for delayed in 0..2 {
        let root = tempfile::tempdir().unwrap();
        let (plan, store, _) = setup(root.path(), GpuChoice::All);
        let directory = plan.state_dir.join("managed-llama");
        let study = plan.study(&store.load().unwrap().stamp).unwrap();
        let routers = Arc::new(Mutex::new(Vec::<u32>::new()));
        let mut child = tokio::process::Command::new("/bin/cat")
            .env_clear()
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut pending = Box::pin(study.survey(
            RouterKind::FailSecond {
                routers: routers.clone(),
                delayed,
                child: child.id().unwrap(),
            },
            Cancellation::default(),
        ));
        tokio::select! {
            _ = &mut pending => panic!("retired without proof of child exit"),
            _ = tokio::time::sleep(Duration::from_secs(12)) => panic!("peer shutdown blocked"),
            () = async {
                loop {
                    let pids=routers.lock().unwrap().clone();
                    if pids.len()==2 && pids.iter().all(|pid| !Path::new(&format!("/proc/{pid}")).exists()) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        assert!(matches!(
            engine_lease(&directory),
            Err(LlamaError::PreviousEngineAlive)
        ));
        drop(child.stdin.take());
        assert!(child.wait().await.unwrap().success());
        assert!(
            timeout(Duration::from_secs(5), pending)
                .await
                .unwrap()
                .is_err()
        );
        drop(settled_engine_lease(&directory).await.unwrap());
    }
}

#[tokio::test]
async fn a_change_during_the_first_count_stops_the_next_calibration_send() {
    change_while_pending(true).await;
}

#[tokio::test]
async fn a_change_during_the_last_slot_check_stops_dispatch() {
    change_while_pending(false).await;
}

async fn change_while_pending(counting: bool) {
    for changed_settings in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let (plan, store, reader) = setup(root.path(), GpuChoice::All);
        let directory = plan.state_dir.join("managed-llama");
        let study = plan.study(&store.load().unwrap().stamp).unwrap();
        let kind = if counting {
            RouterKind::StallCount
        } else {
            RouterKind::StallSlot
        };
        let mut pending = Box::pin(study.survey(kind, Cancellation::default()));
        let paused = paused(&directory, &mut pending, 1).await.pop().unwrap();
        let counts = requests(&directory, "counts");
        if counting {
            assert_eq!(counts, 1);
        } else {
            assert!(counts >= 3);
        }
        assert_eq!(requests(&directory, "sends"), 0);
        if changed_settings {
            let entry = store.load().unwrap();
            let mut settings = entry.settings;
            settings.capacity.gpus = budgets(99);
            store.update(&entry.stamp, settings).unwrap();
        } else {
            reader.0.lock().unwrap().apps.push(GpuComputeApp {
                gpu_uuid: FIRST.into(),
                pid: 1234,
                used_mib: None,
            });
        }
        std::fs::remove_file(paused).unwrap();
        assert!(
            timeout(Duration::from_secs(10), pending)
                .await
                .unwrap()
                .is_err()
        );
        exited(&directory, 2).await;
        assert_eq!(requests(&directory, "sends"), 0);
        assert_eq!(requests(&directory, "counts"), counts);
    }
}

#[tokio::test]
async fn a_broken_stream_cancels_its_stalled_peer() {
    for card in [FIRST, SECOND] {
        let root = tempfile::tempdir().unwrap();
        let (plan, store, _) = setup(root.path(), GpuChoice::All);
        let directory = plan.state_dir.join("managed-llama");
        let study = plan.study(&store.load().unwrap().stamp).unwrap();
        let mut pending = Box::pin(study.survey(fixture(Some(2)), Cancellation::default()));
        let stalls = paused(&directory, &mut pending, 2).await;
        assert_eq!(requests(&directory, "sends"), 4);
        let failed = stalls
            .iter()
            .position(|path| std::fs::read_to_string(path.with_file_name("card")).unwrap() == card)
            .unwrap();
        // Drop one response mid-stream. Its peer has already sent a first
        // frame and would remain open for 30 seconds if joined normally.
        std::fs::write(stalls[failed].with_file_name("truncate-stream"), []).unwrap();
        std::fs::remove_file(&stalls[failed]).unwrap();
        let error = timeout(Duration::from_secs(10), pending)
            .await
            .unwrap()
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("closed before the response finished"),
            "{error}"
        );
        assert!(stalls[1 - failed].exists());
        exited(&directory, 2).await;
        assert_eq!(requests(&directory, "sends"), 4);
    }
}

#[tokio::test]
async fn cancellation_retires_both_workers_but_waits_for_inventory_to_exit() {
    use tokio::sync::oneshot;
    let root = tempfile::tempdir().unwrap();
    let (plan, store, reader) = setup(root.path(), GpuChoice::All);
    let directory = plan.state_dir.join("managed-llama");
    let study = plan.study(&store.load().unwrap().stamp).unwrap();
    let stop = Cancellation::default();
    let mut pending = Box::pin(study.survey(fixture(Some(1)), stop.clone()));
    let pause = paused(&directory, &mut pending, 1).await.pop().unwrap();
    let (entered, seen) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    *reader.1.lock().unwrap() = Some(ReadPause { entered, release });
    std::fs::remove_file(pause).unwrap();
    tokio::select! {
        _ = &mut pending => panic!("missing post-answer check"),
        result = timeout(Duration::from_secs(5), seen) => result.unwrap().unwrap(),
    }
    stop.cancel();
    let workers: Vec<_> = guarded::generations(&directory)
        .into_iter()
        .map(|path| {
            let pid = std::fs::read_to_string(path.join("model-pid")).unwrap();
            PathBuf::from(format!("/proc/{pid}"))
        })
        .collect();
    assert_eq!(workers.len(), 2);
    tokio::select! {
        _ = &mut pending => panic!("returned with a live inventory check"),
        _ = tokio::time::sleep(Duration::from_secs(10)) => panic!("failed to retire both workers"),
        _ = async {
            while workers.iter().any(|path| path.exists()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        } => {}
    }
    assert!(
        timeout(Duration::from_millis(250), &mut pending)
            .await
            .is_err()
    );
    resume.send(()).unwrap();
    assert!(
        timeout(Duration::from_secs(5), pending)
            .await
            .unwrap()
            .is_err()
    );
    exited(&directory, 2).await;
    assert_eq!(requests(&directory, "sends"), 1);
}

#[tokio::test]
async fn a_dead_idle_peer_interrupts_a_stalled_count() {
    use rustix::process::{Pid, Signal, kill_process};
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), GpuChoice::All);
    let directory = plan.state_dir.join("managed-llama");
    let study = plan.study(&store.load().unwrap().stamp).unwrap();
    let mut pending = Box::pin(study.survey(RouterKind::StallCount, Cancellation::default()));
    let pause = paused(&directory, &mut pending, 1).await.pop().unwrap();
    let idle = guarded::generations(&directory)
        .into_iter()
        .find(|work| !work.join("pause-stream").exists())
        .unwrap();
    let pid = std::fs::read_to_string(idle.join("model-pid"))
        .unwrap()
        .parse()
        .unwrap();
    kill_process(Pid::from_raw(pid).unwrap(), Signal::KILL).unwrap();
    let result = timeout(Duration::from_secs(10), pending).await.unwrap();
    let err = result.err().unwrap();
    assert!(err.to_string().contains("worker exited"), "{err}");
    assert!(pause.exists());
    exited(&directory, 2).await;
    assert_eq!(requests(&directory, "counts"), 1);
    assert_eq!(requests(&directory, "sends"), 0);
}

#[tokio::test]
async fn a_settings_change_while_listing_compute_jobs_prevents_dispatch() {
    use tokio::sync::oneshot;
    let root = tempfile::tempdir().unwrap();
    let (plan, store, reader) = setup(root.path(), GpuChoice::All);
    let directory = plan.state_dir.join("managed-llama");
    let study = plan.study(&store.load().unwrap().stamp).unwrap();
    let mut pending = Box::pin(study.survey(RouterKind::StallSlot, Cancellation::default()));
    let pause = paused(&directory, &mut pending, 1).await.pop().unwrap();
    let (entered, seen) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    *reader.2.lock().unwrap() = Some(ReadPause { entered, release });
    std::fs::remove_file(pause).unwrap();
    tokio::select! {
        _ = &mut pending => panic!("missing compute check"),
        result = timeout(Duration::from_secs(5), seen) => result.unwrap().unwrap(),
    }
    let entry = store.load().unwrap();
    let mut settings = entry.settings;
    settings.capacity.gpus = budgets(99);
    store.update(&entry.stamp, settings).unwrap();
    resume.send(()).unwrap();
    assert!(
        timeout(Duration::from_secs(10), pending)
            .await
            .unwrap()
            .is_err()
    );
    exited(&directory, 2).await;
    assert_eq!(requests(&directory, "sends"), 0);
}

#[tokio::test]
async fn cancellation_keeps_both_leases_until_the_loader_read_finishes() {
    use crate::engine::llama::engine_lease;
    use tokio::sync::{Notify, oneshot};
    let root = tempfile::tempdir().unwrap();
    let (plan, store, _) = setup(root.path(), GpuChoice::All);
    let directory = plan.state_dir.join("managed-llama");
    let weights = std::fs::File::open(plan.verified_weights().unwrap().directory).unwrap();
    let study = plan.study(&store.load().unwrap().stamp).unwrap();
    let stop = Cancellation::default();
    let (entered, seen) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    let pause = Mutex::new(Some(ReadPause { entered, release }));
    let work = directory.clone();
    let retired = Arc::new(Notify::new());
    let kind = RouterKind::SurveyRead {
        on_read: Arc::new(move || {
            // Arm only the final memory sample, after both concurrent sends.
            if requests(&work, "sends") == 4 {
                let pause = pause.lock().unwrap().take().unwrap();
                let _ = pause.entered.send(());
                let _ = pause.release.blocking_recv();
            }
        }),
        retired: retired.clone(),
    };
    let mut pending = Box::pin(study.survey(kind, stop.clone()));
    tokio::select! {
        _ = &mut pending => panic!("missing final loader read"),
        result = timeout(Duration::from_secs(15), seen) => result.unwrap().unwrap(),
    }
    stop.cancel();
    // On this single-threaded runtime the owner runs to its next await
    // after signalling retirement. Keep the blocking thread paused.
    tokio::select! {
        biased;
        _ = &mut pending => panic!("returned with a live loader read"),
        result = timeout(Duration::from_secs(10), retired.notified()) => result.unwrap(),
    }
    assert!(matches!(
        engine_lease(&directory),
        Err(LlamaError::PreviousEngineAlive)
    ));
    assert_eq!(
        fs2::FileExt::try_lock_exclusive(&weights)
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    workers_exited(&directory, 2);
    resume.send(()).unwrap();
    let err = timeout(Duration::from_secs(5), pending)
        .await
        .unwrap()
        .err()
        .unwrap();
    assert!(err.to_string().contains("Calibration cancelled"), "{err}");
    exited(&directory, 2).await;
    fs2::FileExt::try_lock_exclusive(&weights).unwrap();
    assert_eq!(requests(&directory, "sends"), 4);
}

#[tokio::test]
async fn dispatch_checks_the_original_settings_after_a_successful_review() {
    // After the overhead count, another count is required. After sizing,
    // the last slot review is followed by the completion dispatch guard.
    for count in [3, 1] {
        let root = tempfile::tempdir().unwrap();
        let (plan, store, _) = setup(root.path(), GpuChoice::All);
        let directory = plan.state_dir.join("managed-llama");
        let study = plan.study(&store.load().unwrap().stamp).unwrap();
        let work = directory.clone();
        let changed = Arc::new(std::sync::OnceLock::new());
        let observed = changed.clone();
        let kind = RouterKind::AfterReview(Arc::new(move || {
            if requests(&work, "counts") == count {
                observed.get_or_init(|| {
                    assert_eq!(requests(&work, "sends"), 0);
                    let entry = store.load().unwrap();
                    let mut settings = entry.settings;
                    settings.capacity.gpus = budgets(99);
                    store.update(&entry.stamp, settings).unwrap();
                });
            }
        }));
        let result = timeout(
            Duration::from_secs(15),
            study.survey(kind, Cancellation::default()),
        )
        .await
        .unwrap();
        assert!(changed.get().is_some() && result.is_err());
        exited(&directory, 2).await;
        assert_eq!(requests(&directory, "counts"), count);
        assert_eq!(requests(&directory, "sends"), 0);
    }
}
