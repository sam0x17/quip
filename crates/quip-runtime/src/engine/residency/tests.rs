use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// An engine that records which models it has loaded, and fails if a
/// request reaches it while another model is loaded.
#[derive(Default)]
struct FakeEngine {
    loaded: Mutex<Vec<String>>,
    events: Mutex<Vec<String>>,
    unloads: AtomicUsize,
    /// Unloads fail this many times first.
    failures: Mutex<usize>,
    overlapped: AtomicBool,
}

impl FakeEngine {
    /// A request for `model` reaches the engine, which loads it.
    fn serve(&self, model: &str) {
        let mut loaded = self.loaded.lock().unwrap();
        if loaded.iter().any(|other| other != model) {
            self.overlapped.store(true, Ordering::SeqCst);
        }
        if !loaded.iter().any(|other| other == model) {
            loaded.push(model.to_owned());
            self.events.lock().unwrap().push(format!("load {model}"));
        }
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

struct FakeUnload(Arc<FakeEngine>);

impl Unload for FakeUnload {
    fn unload<'a>(&'a self, model: &'a str) -> UnloadFuture<'a> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let mut failures = self.0.failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                return Err("still loading".into());
            }
            drop(failures);
            self.0.unloads.fetch_add(1, Ordering::SeqCst);
            self.0
                .loaded
                .lock()
                .unwrap()
                .retain(|loaded| loaded != model);
            self.0
                .events
                .lock()
                .unwrap()
                .push(format!("unload {model}"));
            Ok(())
        })
    }
}

fn session(n: u128) -> SessionId {
    format!("00000000-0000-0000-0000-{n:012}").parse().unwrap()
}

fn gate(max_wait: Duration, linger: Duration) -> (Arc<Residency>, Arc<FakeEngine>) {
    let engine = Arc::new(FakeEngine::default());
    let residency = Residency::with_bounds(Arc::new(FakeUnload(engine.clone())), max_wait, linger);
    (residency, engine)
}

/// Whether `future` is still pending after a moment.
async fn pending<F: Future>(future: &mut Pin<Box<F>>) -> bool {
    tokio::time::timeout(Duration::from_millis(50), future.as_mut())
        .await
        .is_err()
}

/// The first request loads its model at once. A request for another model
/// waits while the first is in flight, then the first model is unloaded
/// before the second is admitted, so both are never loaded together.
#[tokio::test]
async fn a_request_for_another_model_waits_for_the_loaded_one_to_drain_and_unload() {
    let (residency, engine) = gate(Duration::from_secs(60), Duration::ZERO);
    let first = residency.admit("qwen4-abliterated", session(1)).await;
    engine.serve("qwen4-abliterated");
    assert_eq!(residency.resident().as_deref(), Some("qwen4-abliterated"));

    let mut standard = Box::pin(residency.admit("qwen4-standard", session(2)));
    assert!(pending(&mut standard).await);
    // Another request for the loaded model still goes in.
    let second = residency.admit("qwen4-abliterated", session(3)).await;
    engine.serve("qwen4-abliterated");
    drop(first);
    assert!(
        pending(&mut standard).await,
        "one request is still in flight"
    );
    assert_eq!(engine.unloads.load(Ordering::SeqCst), 0);
    drop(second);
    let admitted = tokio::time::timeout(Duration::from_secs(10), standard)
        .await
        .expect("the switch follows the last request");
    engine.serve("qwen4-standard");
    assert_eq!(
        engine.events(),
        [
            "load qwen4-abliterated",
            "unload qwen4-abliterated",
            "load qwen4-standard"
        ]
    );
    assert!(!engine.overlapped.load(Ordering::SeqCst));
    assert_eq!(residency.resident().as_deref(), Some("qwen4-standard"));
    drop(admitted);
}

/// A chat that switches its own model does not wait for itself to come
/// back: the switch happens as soon as its last request has ended.
#[tokio::test]
async fn a_chat_switching_its_own_model_does_not_linger() {
    let (residency, engine) = gate(Duration::from_secs(60), Duration::from_secs(60));
    drop(residency.admit("qwen4-abliterated", session(1)).await);
    engine.serve("qwen4-abliterated");
    let started = Instant::now();
    let admitted = tokio::time::timeout(
        Duration::from_secs(5),
        residency.admit("qwen4-standard", session(1)),
    )
    .await
    .expect("the switch waits for nothing");
    engine.serve("qwen4-standard");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(engine.unloads.load(Ordering::SeqCst), 1);
    assert!(!engine.overlapped.load(Ordering::SeqCst));
    drop(admitted);
}

/// Another chat's request that ended a moment ago keeps its model for the
/// linger, then the waiting model loads.
#[tokio::test]
async fn the_loaded_model_lingers_for_a_chat_between_its_requests() {
    let (residency, engine) = gate(Duration::from_secs(60), Duration::from_millis(300));
    drop(residency.admit("qwen4-abliterated", session(1)).await);
    engine.serve("qwen4-abliterated");
    let mut standard = Box::pin(residency.admit("qwen4-standard", session(2)));
    assert!(pending(&mut standard).await);
    // The first chat's next request, after its tools, keeps the model.
    let next = residency.admit("qwen4-abliterated", session(1)).await;
    drop(next);
    assert_eq!(engine.unloads.load(Ordering::SeqCst), 0);
    let admitted = tokio::time::timeout(Duration::from_secs(10), standard)
        .await
        .expect("the linger ends");
    engine.serve("qwen4-standard");
    assert_eq!(engine.unloads.load(Ordering::SeqCst), 1);
    assert!(!engine.overlapped.load(Ordering::SeqCst));
    drop(admitted);
}

/// Once the oldest request for another model has waited the bound, new
/// requests for the loaded model wait, so it drains and the other loads,
/// and the held requests follow once it is their turn.
#[tokio::test]
async fn a_request_that_waited_the_bound_stops_new_requests_for_the_loaded_model() {
    let (residency, engine) = gate(Duration::from_millis(200), Duration::from_secs(60));
    let busy = residency.admit("qwen4-abliterated", session(1)).await;
    engine.serve("qwen4-abliterated");
    let mut standard = Box::pin(residency.admit("qwen4-standard", session(2)));
    assert!(pending(&mut standard).await);
    tokio::time::sleep(Duration::from_millis(250)).await;
    let mut held = Box::pin(residency.admit("qwen4-abliterated", session(1)));
    assert!(
        pending(&mut held).await,
        "the loaded model takes no new request"
    );
    drop(busy);
    // The lingering chat no longer counts: the bound has passed.
    let admitted = tokio::time::timeout(Duration::from_secs(10), standard)
        .await
        .expect("the waiting model loads");
    engine.serve("qwen4-standard");
    assert!(pending(&mut held).await);
    drop(admitted);
    let back = tokio::time::timeout(Duration::from_secs(10), held)
        .await
        .expect("the held request follows");
    engine.serve("qwen4-abliterated");
    assert_eq!(engine.unloads.load(Ordering::SeqCst), 2);
    assert!(!engine.overlapped.load(Ordering::SeqCst));
    drop(back);
}

/// Two chats on two models, each sending requests with short tool gaps,
/// never have both models loaded and switch in bursts, far fewer times than
/// they send requests, with no request waiting much past the bound.
#[tokio::test]
async fn two_chats_on_two_models_alternate_in_bursts_within_the_bound() {
    let max_wait = Duration::from_millis(400);
    let (residency, engine) = gate(max_wait, Duration::from_millis(150));
    let longest = Arc::new(Mutex::new(Duration::ZERO));
    let chat = |model: &'static str, id: u128| {
        let residency = residency.clone();
        let engine = engine.clone();
        let longest = longest.clone();
        tokio::spawn(async move {
            for _ in 0..12 {
                let asked = Instant::now();
                let admission = residency.admit(model, session(id)).await;
                let waited = asked.elapsed();
                {
                    let mut longest = longest.lock().unwrap();
                    *longest = (*longest).max(waited);
                }
                engine.serve(model);
                // The reply streams, then the chat runs its tools.
                tokio::time::sleep(Duration::from_millis(30)).await;
                drop(admission);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    };
    let one = chat("qwen4-abliterated", 1);
    let two = chat("qwen4-standard", 2);
    tokio::time::timeout(Duration::from_secs(60), async {
        one.await.unwrap();
        two.await.unwrap();
    })
    .await
    .expect("both chats finish");
    assert!(!engine.overlapped.load(Ordering::SeqCst));
    let loads = engine
        .events()
        .iter()
        .filter(|event| event.starts_with("load"))
        .count();
    assert!(loads >= 2, "both models served");
    assert!(
        loads <= 12,
        "{loads} loads for 24 requests: {:?}",
        engine.events()
    );
    // A switch waits for the bound, the request in flight and the unload.
    let longest = *longest.lock().unwrap();
    assert!(longest < max_wait * 5, "a request waited {longest:?}");
}

/// A request that gives up its place lets the next one go, and an unload
/// that fails is tried again before the next model loads.
#[tokio::test]
async fn a_cancelled_waiter_leaves_the_line_and_a_failed_unload_is_retried() {
    let (residency, engine) = gate(Duration::from_secs(60), Duration::ZERO);
    let busy = residency.admit("qwen4-abliterated", session(1)).await;
    engine.serve("qwen4-abliterated");
    let mut cancelled = Box::pin(residency.admit("qwen4-standard", session(2)));
    assert!(pending(&mut cancelled).await);
    drop(cancelled);
    assert!(residency.lock().waiting.is_empty());
    drop(busy);
    // Nothing waits, so the loaded model stays.
    assert_eq!(residency.resident().as_deref(), Some("qwen4-abliterated"));
    assert_eq!(engine.unloads.load(Ordering::SeqCst), 0);

    *engine.failures.lock().unwrap() = 1;
    let admitted = tokio::time::timeout(
        Duration::from_secs(10),
        residency.admit("qwen4-standard", session(3)),
    )
    .await
    .expect("the retried unload lets it in");
    engine.serve("qwen4-standard");
    assert_eq!(engine.unloads.load(Ordering::SeqCst), 1);
    assert!(!engine.overlapped.load(Ordering::SeqCst));
    drop(admitted);
}

/// A model the engine unloads by itself once idle no longer reads as
/// loaded, while one with a request in flight always does.
#[tokio::test]
async fn the_loaded_model_reads_as_unloaded_after_the_engine_s_idle_timeout() {
    let engine = Arc::new(FakeEngine::default());
    let residency = Residency::build(
        Arc::new(FakeUnload(engine)),
        Duration::from_secs(60),
        Duration::ZERO,
        Some(Duration::from_millis(100)),
    );
    assert_eq!(residency.resident(), None);
    let busy = residency.admit("qwen4-abliterated", session(1)).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(residency.resident().as_deref(), Some("qwen4-abliterated"));
    drop(busy);
    assert_eq!(residency.resident().as_deref(), Some("qwen4-abliterated"));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(residency.resident(), None);
    drop(residency.admit("qwen4-abliterated", session(2)).await);
    assert_eq!(residency.resident().as_deref(), Some("qwen4-abliterated"));
}
