//! Idle release against an in-process fake of the llama.cpp router API. A real
//! `sleep` process stands in for the model's child server, so the tests observe
//! that an unload ends a process rather than only changing a status string.

use super::*;
use crate::engine::llama::model_activity;
use quip_types::EngineActivity;
use rustix::process::{Pid, test_kill_process};
use serde_json::{Value, json};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Mutex,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
};

const KEY: &str = "fixture-api-key";
const MODEL: &str = "local-qwen4";
const IDLE: Duration = Duration::from_millis(250);

#[derive(Default)]
struct RouterState {
    status: &'static str,
    processing: u64,
    deferred: u64,
    unload_requests: usize,
    unload_delay: Duration,
    model: Option<Child>,
}

#[derive(Clone)]
struct FakeRouter {
    address: SocketAddrV4,
    state: Arc<Mutex<RouterState>>,
}

impl FakeRouter {
    async fn start() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            unreachable!("bound an IPv4 listener")
        };
        let router = Self {
            address,
            state: Arc::new(Mutex::new(RouterState {
                status: "unloaded",
                ..RouterState::default()
            })),
        };
        let serving = router.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serving.clone().serve(stream));
            }
        });
        router
    }

    fn router(&self, owned: bool) -> Router {
        Router {
            control: Arc::new(Control::new(self.address, KEY.into()).unwrap()),
            model_id: MODEL.into(),
            owned: Arc::new(move || owned),
        }
    }

    fn with<T>(&self, change: impl FnOnce(&mut RouterState) -> T) -> T {
        change(&mut self.state.lock().unwrap())
    }

    fn status(&self) -> &'static str {
        self.with(|state| state.status)
    }

    fn unload_requests(&self) -> usize {
        self.with(|state| state.unload_requests)
    }

    fn model_pid(&self) -> Option<u32> {
        self.with(|state| state.model.as_ref().and_then(Child::id))
    }

    /// Send an inference request directly, as the provider would after dispatch.
    async fn request(&self) {
        let response = reqwest::Client::new()
            .post(format!("http://{}/v1/chat/completions", self.address))
            .bearer_auth(KEY)
            .body(json!({"model": MODEL}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }

    async fn wait_for(&self, status: &str) {
        timeout(Duration::from_secs(10), async {
            while self.status() != status {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("router never reported {status}"));
    }

    async fn serve(self, stream: TcpStream) {
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let mut request = line.split_whitespace();
        let method = request.next().unwrap_or_default().to_owned();
        let path = request.next().unwrap_or_default().to_owned();
        let (mut length, mut authorized) = (0, false);
        loop {
            line.clear();
            if stream.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let value = value.trim();
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.parse().unwrap();
                } else if name.eq_ignore_ascii_case("authorization") {
                    authorized = value == format!("Bearer {KEY}");
                }
            }
        }
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        let (status, reply) = if authorized {
            self.respond(&method, &path, &body)
        } else {
            ("401 Unauthorized", "{}".to_owned())
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        );
        let _ = stream.get_mut().write_all(response.as_bytes()).await;
        let _ = stream.get_mut().shutdown().await;
    }

    fn respond(&self, method: &str, path: &str, body: &[u8]) -> (&'static str, String) {
        let mut state = self.state.lock().unwrap();
        match (method, path) {
            ("GET", "/v1/models") => (
                "200 OK",
                json!({"data": [{"id": MODEL, "status": {"value": state.status}}]}).to_string(),
            ),
            ("GET", "/metrics?model=local-qwen4&autoload=false") => (
                "200 OK",
                format!(
                    "llamacpp:requests_processing {}\nllamacpp:requests_deferred {}\n",
                    state.processing, state.deferred
                ),
            ),
            ("POST", "/models/unload") => {
                assert_eq!(
                    serde_json::from_slice::<Value>(body).unwrap(),
                    json!({"model": MODEL})
                );
                if !matches!(state.status, "loaded" | "sleeping") {
                    return ("400 Bad Request", r#"{"error":"not running"}"#.into());
                }
                state.unload_requests += 1;
                // Like llama.cpp, keep reporting the model until its child exits.
                let model = state.model.take();
                let delay = state.unload_delay;
                let shared = self.state.clone();
                tokio::spawn(async move {
                    sleep(delay).await;
                    if let Some(mut model) = model {
                        model.kill().await.unwrap();
                    }
                    shared.lock().unwrap().status = "unloaded";
                });
                ("200 OK", r#"{"success":true}"#.into())
            }
            ("POST", "/v1/chat/completions") => {
                // The router loads an unloaded model for the request.
                if state.status == "unloaded" {
                    state.model = Some(spawn_model());
                    state.status = "loaded";
                }
                ("200 OK", "{}".into())
            }
            _ => ("404 Not Found", "{}".into()),
        }
    }
}

fn spawn_model() -> Child {
    Command::new("/bin/sleep")
        .arg("600")
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

fn alive(pid: u32) -> bool {
    test_kill_process(Pid::from_raw(pid as i32).unwrap()).is_ok()
}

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

/// One gated inference request, the way the executor admits and dispatches it.
async fn infer(activity: &Arc<Activity>, router: &FakeRouter) -> ActivityLease {
    let lease = activity.lease();
    activity.settled().await;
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
        router.router(true).release().await.unwrap(),
        Release::Unloaded
    );
    assert_eq!(router.status(), "unloaded");
    assert!(!alive(model));
    // Unloaded models need no request to the router.
    assert_eq!(
        router.router(true).release().await.unwrap(),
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
        router.router(false).release().await,
        Err(LlamaError::ListenerUnverified)
    ));
    assert_eq!(router.unload_requests(), 0);
    assert_eq!(router.status(), "loaded");
    router.router(true).release().await.unwrap();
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
