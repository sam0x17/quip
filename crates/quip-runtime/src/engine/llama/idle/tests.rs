//! Idle release against the in-process fake of the llama.cpp router API. A
//! real `sleep` process stands in for the model's child server, so the tests
//! observe that an unload ends a process rather than only changing a status
//! string.

use super::*;
use crate::engine::llama::{
    fake_router::{FakeRouter, MetricsScript, RouterState, alive},
    model_activity,
};
use quip_types::EngineActivity;

const IDLE: Duration = Duration::from_millis(250);

struct Controller(tokio::task::JoinHandle<()>);

impl Drop for Controller {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn control(activity: &Arc<Activity>, router: &FakeRouter) -> Controller {
    control_with(activity, router, Arc::default())
}

fn control_with(
    activity: &Arc<Activity>,
    router: &FakeRouter,
    transition: Arc<RwLock<()>>,
) -> Controller {
    Controller(tokio::spawn(run(
        activity.clone(),
        transition,
        router.router(true),
        IDLE,
    )))
}

/// One gated inference request, the way the executor admits and dispatches
/// it: the dispatch check loads an unloaded model before the request.
async fn infer(activity: &Arc<Activity>, router: &FakeRouter) -> ActivityLease {
    let lease = activity.lease();
    activity.settled().await;
    router.load().await;
    router.request().await;
    lease
}

#[tokio::test]
async fn idle_release_ends_the_model_process_after_the_last_lease_and_reloads_on_demand() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    let _controller = control(&activity, &router);

    let lease = infer(&activity, &router).await;
    let first = router.model_pid().unwrap();
    assert_eq!(router.status(), "loaded");
    // An admitted, queued or running request holds its lease. No unload
    // starts while it exists, however long the request takes.
    sleep(IDLE * 3).await;
    assert_eq!(router.status(), "loaded");
    assert_eq!(router.unload_requests(), 0);
    assert!(alive(first));

    drop(lease);
    router.wait_for("unloaded").await;
    assert_eq!(router.unload_requests(), 1);
    assert!(!alive(first), "the model process must exit, not sleep");

    // The next request loads the model again in a new child process.
    let lease = infer(&activity, &router).await;
    let second = router.model_pid().unwrap();
    assert_ne!(first, second);
    assert!(alive(second));
    assert_eq!(router.status(), "loaded");
    drop(lease);
    router.wait_for("unloaded").await;
    assert_eq!(router.unload_requests(), 2);
    assert!(!alive(second));
    assert_eq!(activity.leases(), 0);
}

#[tokio::test]
async fn router_activity_outside_quip_leases_keeps_the_model_loaded() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    drop(infer(&activity, &router).await);
    let model = router.model_pid().unwrap();
    let busy_cases: [fn(&mut RouterState); 3] = [
        |state| state.processing = 1,
        |state| state.deferred = 1,
        |state| state.status = "loading",
    ];
    for busy in busy_cases {
        router.with(|state| {
            (state.status, state.processing, state.deferred) = ("loaded", 0, 0);
            busy(state);
        });
        let controller = control(&activity, &router);
        sleep(IDLE * 3).await;
        drop(controller);
        assert_eq!(router.unload_requests(), 0);
        assert!(alive(model));
    }

    router.with(|state| (state.status, state.processing, state.deferred) = ("loaded", 0, 0));
    let _controller = control(&activity, &router);
    router.wait_for("unloaded").await;
    assert_eq!(router.unload_requests(), 1);
    assert!(!alive(model));
}

/// Requests sent straight to the router, as a benchmark holding the
/// router's key would, every third of an idle period for `periods` periods.
async fn direct_requests(router: &FakeRouter, periods: u32) {
    for _ in 0..periods * 3 {
        router.request().await;
        sleep(IDLE / 3).await;
    }
}

#[tokio::test]
async fn direct_requests_that_advance_the_token_counters_keep_the_model_loaded() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    let _controller = control(&activity, &router);
    drop(infer(&activity, &router).await);
    let model = router.model_pid().unwrap();
    // Each request finishes at once, so the router never reports one in
    // progress at a check. Only the counters show the work.
    direct_requests(&router, 4).await;
    assert_eq!(router.unload_requests(), 0);
    assert!(alive(model));

    // Once the direct client stops, the counters stay put and the idle
    // period runs out.
    let stopped = Instant::now();
    router.wait_for("unloaded").await;
    assert!(stopped.elapsed() >= IDLE / 2, "{:?}", stopped.elapsed());
    assert_eq!(router.unload_requests(), 1);
    assert!(!alive(model));
}

#[test]
fn the_fake_router_prints_counters_as_the_pinned_server_does() {
    use crate::engine::llama::fake_router::stream_double;
    for (value, printed) in [
        (0.0, "0"),
        (4_096.0, "4096"),
        (164.598_2, "164.598"),
        (1_234_567.0, "1.23457e+06"),
        (1_234_569.0, "1.23457e+06"),
        (12_000_000.0, "1.2e+07"),
        (0.002, "0.002"),
    ] {
        assert_eq!(stream_double(value), printed);
    }
}

#[tokio::test]
async fn direct_requests_below_the_printed_token_precision_still_keep_the_model_loaded() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    let _controller = control(&activity, &router);
    drop(infer(&activity, &router).await);
    let model = router.model_pid().unwrap();
    // A long benchmark session pushed the token and decode totals past the
    // printed precision, so the dozen requests below leave their printed
    // values unchanged. Only the seconds show each request.
    router.with(|state| {
        state.prompt_tokens = 123_456_000;
        state.predicted_tokens = 12_345_600;
        state.prompt_seconds = 164.5;
        state.predicted_seconds = 950.0;
        state.decodes = 125_000_000;
    });
    direct_requests(&router, 4).await;
    assert_eq!(router.unload_requests(), 0);
    assert!(alive(model));
    router.wait_for("unloaded").await;
    assert!(!alive(model));
}

#[tokio::test]
async fn a_load_quip_did_not_request_restarts_the_idle_period() {
    let idle = Duration::from_millis(500);
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    let _controller = Controller(tokio::spawn(run(
        activity.clone(),
        Arc::default(),
        router.router(true),
        idle,
    )));
    // A direct client loads the model without any Quip lease, so Quip's own
    // activity says the router has been idle since the controller started
    // and read the router.
    sleep(idle / 5).await;
    let loaded = Instant::now();
    router.load().await;
    let model = router.model_pid().unwrap();
    router.wait_for("unloaded").await;
    // The first check saw the new worker and restarted the idle period; the
    // second found nothing new.
    assert!(loaded.elapsed() >= idle * 3 / 2, "{:?}", loaded.elapsed());
    assert_eq!(router.unload_requests(), 1);
    assert!(!alive(model));
}

#[tokio::test]
async fn unchanged_token_counters_let_the_idle_period_run_out() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    let _controller = control(&activity, &router);
    let lease = infer(&activity, &router).await;
    let model = router.model_pid().unwrap();
    // Quip's own request advanced the counters while its lease was held.
    assert!(router.with(|state| state.prompt_tokens) > 0);
    drop(lease);
    router.wait_for("unloaded").await;
    assert_eq!(router.unload_requests(), 1);
    assert!(!alive(model));
}

async fn wait_for_metrics(router: &FakeRouter, ready: impl Fn(&RouterState) -> bool) {
    timeout(Duration::from_secs(5), async {
        while !router.with(|state| ready(state)) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_slow_replacement_sample_cannot_spend_the_new_idle_period() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    drop(infer(&activity, &router).await);
    let (resume, paused) = tokio::sync::oneshot::channel();
    router.with(|state| {
        // Miss the initial reading. Hold the new baseline after the
        // first deadline until the direct request has completed.
        state.fail_metric_read = Some(state.metric_reads + 1);
        state.pause_metric_read = Some((state.metric_reads + 3, paused));
    });
    let _controller = control(&activity, &router);
    wait_for_metrics(&router, |state| state.pause_metric_read.is_none()).await;
    sleep(IDLE).await;
    router.request().await;
    let finished = Instant::now();
    resume.send(()).unwrap();
    router.wait_for("unloaded").await;
    assert!(finished.elapsed() >= IDLE, "counted the slow read as idle");
    assert_eq!(router.unload_requests(), 1);
}

#[tokio::test]
async fn work_while_waiting_for_a_gpu_reading_prevents_idle_release() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    drop(infer(&activity, &router).await);
    let reading = activity.reading.lock().await;
    let deadline = router.with(|state| state.metric_reads + 2);
    let _controller = control(&activity, &router);
    wait_for_metrics(&router, |state| state.metric_reads >= deadline).await;
    // The deadline sample has already been taken. The final reading
    // must compare counters even though both gauges are back to zero.
    router.request().await;
    let finished = Instant::now();
    drop(reading);
    router.wait_for("unloaded").await;
    assert!(finished.elapsed() >= IDLE, "missed work after the deadline");
    assert_eq!(router.unload_requests(), 1);
}

#[tokio::test]
async fn a_missing_metric_read_requires_a_fresh_idle_period() {
    for missed in [1, 2] {
        let router = FakeRouter::start().await;
        let activity = Activity::new();
        drop(infer(&activity, &router).await);
        let model = router.model_pid().unwrap();
        let first = router.with(|state| {
            state.fail_metric_read = Some(state.metric_reads + missed);
            state.metric_reads + 1
        });
        let _controller = control(&activity, &router);
        wait_for_metrics(&router, |state| state.metric_reads >= first).await;
        // Both gauges have returned to zero by the deadline. A failed
        // baseline or expiry check hides this work from a comparison.
        sleep(IDLE / 2).await;
        router.request().await;
        let finished = Instant::now();
        router.wait_for("unloaded").await;
        assert!(
            finished.elapsed() >= IDLE,
            "premature unload after missed read {missed}"
        );
        assert_eq!(router.unload_requests(), 1);
        assert!(!alive(model));
    }
}

#[tokio::test]
async fn an_unreadable_metrics_page_keeps_the_model_loaded_as_before() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    drop(infer(&activity, &router).await);
    let model = router.model_pid().unwrap();
    router.with(|state| state.metrics = MetricsScript::Unreadable);
    let _controller = control(&activity, &router);
    // The busy check cannot read the router, so nothing is unloaded.
    sleep(IDLE * 3).await;
    assert_eq!(router.unload_requests(), 0);
    assert!(alive(model));

    // A server without token counters is idle once its gauges say so.
    router.with(|state| state.metrics = MetricsScript::RequestsOnly);
    router.wait_for("unloaded").await;
    assert_eq!(router.unload_requests(), 1);
    assert!(!alive(model));
}

#[tokio::test]
async fn a_prepared_engine_stop_suspends_idle_release() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    drop(infer(&activity, &router).await);
    let model = router.model_pid().unwrap();
    let transition = Arc::new(RwLock::new(()));
    let stopping = transition.clone().try_write_owned().unwrap();
    let _controller = control_with(&activity, &router, transition);
    sleep(IDLE * 3).await;
    assert_eq!(router.unload_requests(), 0);
    assert!(alive(model));
    // A stop that does not proceed leaves idle release in place.
    drop(stopping);
    router.wait_for("unloaded").await;
    assert!(!alive(model));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_that_waits_for_an_unload_can_take_the_transition_at_once() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    drop(infer(&activity, &router).await);
    router.with(|state| state.unload_delay = Duration::from_millis(300));
    let transition = Arc::new(RwLock::new(()));
    let _controller = control_with(&activity, &router, transition.clone());
    timeout(Duration::from_secs(10), async {
        while router.unload_requests() == 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(transition.clone().try_write_owned().is_err());
    // This is the order `prepare_stop` uses.
    activity.settled().await;
    assert!(transition.try_write_owned().is_ok());
    assert_eq!(router.status(), "unloaded");
}

#[tokio::test]
async fn a_request_admitted_during_an_unload_waits_for_the_child_to_exit() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    drop(infer(&activity, &router).await);
    let first = router.model_pid().unwrap();
    router.with(|state| state.unload_delay = Duration::from_millis(400));
    let _controller = control(&activity, &router);
    timeout(Duration::from_secs(10), async {
        while router.unload_requests() == 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(router.status(), "loaded");

    // A new lease is admitted at once but cannot dispatch to the exiting child.
    let lease = activity.lease();
    activity.settled().await;
    assert_eq!(router.status(), "unloaded");
    assert!(!alive(first));
    router.load().await;
    router.request().await;
    assert!(alive(router.model_pid().unwrap()));
    drop(lease);
}

#[tokio::test]
async fn aborting_the_controller_releases_dispatch_waiting_on_its_unload() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    drop(infer(&activity, &router).await);
    router.with(|state| state.unload_delay = Duration::from_secs(600));
    let controller = control(&activity, &router);
    timeout(Duration::from_secs(10), async {
        while router.unload_requests() == 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let lease = activity.lease();
    assert!(
        timeout(Duration::from_millis(200), activity.settled())
            .await
            .is_err()
    );
    // Stopping the engine aborts the controller before stopping the router.
    drop(controller);
    timeout(Duration::from_secs(1), activity.settled())
        .await
        .unwrap();
    drop(lease);
}

#[tokio::test]
async fn a_sleeping_model_from_an_older_preset_is_unloaded_too() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    drop(infer(&activity, &router).await);
    let model = router.model_pid().unwrap();
    router.with(|state| state.status = "sleeping");
    assert_eq!(
        router.router(true).release(None).await.unwrap(),
        Release::Unloaded
    );
    assert_eq!(router.status(), "unloaded");
    assert!(!alive(model));
    // Unloaded models need no request to the router.
    assert_eq!(
        router.router(true).release(None).await.unwrap(),
        Release::Unloaded
    );
    assert_eq!(router.unload_requests(), 1);
}

#[tokio::test]
async fn release_never_sends_the_key_to_an_unverified_listener() {
    let router = FakeRouter::start().await;
    let activity = Activity::new();
    drop(infer(&activity, &router).await);
    assert!(matches!(
        router.router(false).release(None).await,
        Err(LlamaError::ListenerUnverified)
    ));
    assert_eq!(router.unload_requests(), 0);
    assert_eq!(router.status(), "loaded");
    router.router(true).release(None).await.unwrap();
}

#[test]
fn unload_waits_for_every_lease_and_a_full_idle_period() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    runtime.block_on(async {
        let activity = Activity::new();
        let transition = Arc::new(RwLock::new(()));
        let begin =
            |idle| activity.begin_unload(idle, transition.clone().try_read_owned().unwrap());
        let lease = activity.lease();
        let second = activity.lease();
        assert!(begin(Duration::ZERO).is_none());
        drop(lease);
        assert!(begin(Duration::ZERO).is_none());
        drop(second);
        assert!(begin(Duration::from_secs(60)).is_none());
        let unloading = begin(Duration::ZERO).unwrap();
        assert!(begin(Duration::ZERO).is_none());
        // Leases remain available during an unload; dispatch waits instead.
        let waiting = activity.lease();
        assert_eq!(activity.leases(), 1);
        assert!(
            timeout(Duration::from_millis(20), activity.settled())
                .await
                .is_err()
        );
        assert!(transition.clone().try_write_owned().is_err());
        drop(unloading);
        activity.settled().await;
        assert!(transition.try_write_owned().is_ok());
        drop(waiting);
    });
}

#[test]
fn a_gpu_wait_lets_the_idle_period_run_despite_the_leases_queued_behind_it() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    runtime.block_on(async {
        let activity = Activity::new();
        let transition = Arc::new(RwLock::new(()));
        let begin =
            |idle| activity.begin_unload(idle, transition.clone().try_read_owned().unwrap());
        let (waiting, queued) = (activity.lease(), activity.lease());
        assert!(begin(Duration::ZERO).is_none());
        let wait = activity.wait_for_gpu();
        // The idle period starts with the wait.
        assert!(begin(Duration::from_secs(60)).is_none());
        let unloading = begin(Duration::ZERO).unwrap();
        // The next reading waits for the unload to end.
        let mut reading = Box::pin(wait.reading());
        assert!(
            timeout(Duration::from_millis(20), &mut reading)
                .await
                .is_err()
        );
        drop(unloading);
        let reading = reading.await;
        // Ending the wait makes the leases hold the model again.
        drop(wait);
        drop(reading);
        assert!(begin(Duration::ZERO).is_none());
        drop((waiting, queued));
        assert!(begin(Duration::ZERO).is_some());
    });
}

#[test]
fn status_distinguishes_loaded_sleeping_and_unloaded_models() {
    let activity = |state| model_activity(state, (0, 0));
    assert_eq!(
        activity(ModelState::Loaded),
        EngineActivity {
            loaded_models: 1,
            loading_models: 0,
            sleeping_models: 0,
            active_requests: 0,
            queued_requests: 0,
        }
    );
    assert_eq!(activity(ModelState::Sleeping).sleeping_models, 1);
    assert_eq!(activity(ModelState::Sleeping).loaded_models, 0);
    assert_eq!(activity(ModelState::Loading).loading_models, 1);
    let unloaded = activity(ModelState::Unloaded);
    assert_eq!(
        (
            unloaded.loaded_models,
            unloaded.loading_models,
            unloaded.sleeping_models
        ),
        (0, 0, 0)
    );
    assert_eq!(
        model_activity(ModelState::Loaded, (1, 2)),
        EngineActivity {
            loaded_models: 1,
            loading_models: 0,
            sleeping_models: 0,
            active_requests: 1,
            queued_requests: 2,
        }
    );
}

#[tokio::test]
async fn model_load_only_counts_down_an_observed_idle_period() {
    use quip_types::ModelLoad;
    let activity = Activity::new();
    assert_eq!(activity.model_load(), ModelLoad::Unloaded);
    activity.observe(super::ModelState::Loading);
    assert_eq!(activity.model_load(), ModelLoad::Loading);
    activity.observe(super::ModelState::Loaded);
    assert_eq!(activity.model_load(), ModelLoad::Loaded);
    let since = activity.state.borrow().last_activity;
    activity.observed.lock().unwrap().1 = Some((since, since + Duration::from_secs(900)));
    activity.observe(super::ModelState::Loaded);
    assert!(matches!(
        activity.model_load(),
        ModelLoad::Idle {
            remaining_ms: 1..=900_000
        }
    ));
    let lease = activity.lease();
    assert_eq!(activity.model_load(), ModelLoad::Active);
    drop(lease);
    assert_eq!(activity.model_load(), ModelLoad::Loaded);
    activity.observe(super::ModelState::Unloaded);
    assert_eq!(activity.model_load(), ModelLoad::Unloaded);
}
