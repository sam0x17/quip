//! A daemon with a managed oMLX engine (the mock server, whose inference
//! goes to an in-test model server) and scripted probe measurements, in
//! private state and config directories whose paths hold spaces, without
//! `HOME`. Design section 9.3.

#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use super::script::{ProbeScript, ScriptedResult};
use crate::{
    Client, RuntimeError, RuntimePaths,
    capacity::{
        CapacityProfile, CapacityReceipt,
        host::{HostFacts, MacFacts, PlatformFacts},
        read_applied, read_capacity_history, read_probe_run, write_receipt,
    },
    engine::{
        controller::{INHIBITED, INTENT_FILE},
        omlx::{ManagedOmlxPlan, tests::mock_python},
        residency::SWITCH_MAX_WAIT,
    },
    server::{ServeOptions, serve_with_options},
    settings::{
        CapacitySettings, ExecutionSettings, ManagedOmlxSettings, Settings, SettingsBaseline,
        SettingsStore, filesystem::Directory,
    },
};
use quip_types::*;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs,
    future::Future,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
};

/// The automatic ceiling an unmeasured 256 GiB Mac launches with.
const FALLBACK: u64 = 262_144;
// Two aliases fit this much each on the 256 GiB fixture. One fits 1M.
const TWO_COPY_WINDOW: u64 = 872_448;
// 2026-12-09T00:00:00Z
const MEASURED_AT: TimestampMs = 1_796_774_400_000;

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), future)
        .await
        .expect("bounded test step timed out")
}

fn m5_max() -> HostFacts {
    HostFacts {
        os: "macos".into(),
        arch: "aarch64".into(),
        platform: PlatformFacts::Mac(MacFacts {
            model: Some("Mac17,6".into()),
            chip: Some("Apple M5 Max".into()),
            memory_bytes: Some(256 << 30),
            os_version: Some("27.2.1".into()),
            wired_limit_mb: Some(229_376),
            translated: false,
        }),
    }
}

struct Daemon {
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<crate::Result<()>>,
}

struct Harness {
    _root: tempfile::TempDir,
    paths: RuntimePaths,
    python: PathBuf,
    cwd: PathBuf,
    script: Arc<ProbeScript>,
    profile: CapacityProfile,
    /// The saved `instances`, which earlier releases always wrote as 1.
    instances: Option<std::num::NonZeroU32>,
    offload: bool,
    /// The host the daemon reads.
    host: fn() -> HostFacts,
    /// `[capacity] auto_probe`, and the idle window the daemon waits.
    auto_probe: AutoProbe,
    auto_probe_idle: Option<Duration>,
    /// The daemon reads the saved settings, as a service does.
    live_settings: bool,
    /// How long busy chats may keep the engine from draining once a request
    /// waits for an inventory swap, instead of two minutes. The swap still
    /// waits two minutes for the requests in flight.
    swap_wait: Option<Duration>,
    daemon: Option<Daemon>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.shutdown.take().map(|shutdown| shutdown.send(()));
            daemon.task.abort();
        }
        // A probe engine a test left running holds nothing but its sleep.
        if let Some(pid) = self.script.engine()
            && let Some(group) = rustix::process::Pid::from_raw(pid as i32)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
}

impl Harness {
    /// Private directories with spaces in their paths, a mock oMLX whose
    /// instance count is automatic, and probes that report `result` once
    /// released.
    fn new(result: Option<ScriptedResult>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let private = |name: &str| {
            let path = root.path().join(name);
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            path.canonicalize().unwrap()
        };
        let (state, config) = (private("state dir"), private("config dir"));
        let python = private("python dir");
        let cwd = private("project with spaces");
        fs::write(
            cwd.join("notes.txt"),
            "the tool result survives the probe\n",
        )
        .unwrap();
        let paths = RuntimePaths::new(state, config).unwrap();
        let profile = Self::plan_in(&paths, &python, None, false)
            .capacity_target()
            .unwrap()
            .profile;
        Self {
            _root: root,
            paths,
            python,
            cwd,
            script: ProbeScript::new(result),
            profile,
            instances: None,
            offload: false,
            host: m5_max,
            auto_probe: crate::CapacitySettings::default().auto_probe,
            auto_probe_idle: None,
            live_settings: false,
            swap_wait: None,
            daemon: None,
        }
    }

    fn plan_in(
        paths: &RuntimePaths,
        python: &Path,
        instances: Option<std::num::NonZeroU32>,
        offload: bool,
    ) -> ManagedOmlxPlan {
        let managed = ManagedOmlxSettings {
            instances,
            qwen4_ple_ssd_offload: offload,
            ..ManagedOmlxSettings::new(mock_python(python))
        };
        ManagedOmlxPlan::fixture(managed, &paths.config, 256 << 30)
            .with_host(Arc::new(m5_max))
            .with_exec_helper(std::env::current_exe().unwrap())
    }

    /// Save a measurement of `tokens` with `instances` instances.
    fn measure(&self, instances: u32, tokens: u64) {
        let profile = CapacityProfile {
            instances,
            ..self.profile.clone()
        };
        write_receipt(
            &self.paths.state,
            &CapacityReceipt::new(profile, tokens, MEASURED_AT, "fixture probe"),
        )
        .unwrap();
    }

    /// Start and stop a daemon once, so the state directory is Quip's
    /// before a test writes into it.
    async fn initialize(&mut self) {
        drop(self.start().await);
        self.stop().await;
    }

    fn inhibit(&self) {
        Directory::open(&self.paths.state)
            .unwrap()
            .unwrap()
            .write(INTENT_FILE, INHIBITED, || Ok(()))
            .unwrap();
    }

    fn receipt(&self) -> Option<CapacityReceipt> {
        crate::capacity::current_receipt(&self.paths.state, &self.profile)
    }

    /// Start the daemon, retrying while a crashed one still releases the
    /// state lock, and connect.
    async fn start(&mut self) -> Client {
        assert!(self.daemon.is_none());
        bounded(async {
            loop {
                let (shutdown, receiver) = oneshot::channel();
                let options = ServeOptions {
                    managed_omlx: Some(
                        Self::plan_in(&self.paths, &self.python, self.instances, self.offload)
                            .with_host(Arc::new(self.host))
                            .with_capacity(CapacitySettings {
                                auto_probe: self.auto_probe,
                                ..CapacitySettings::default()
                            }),
                    ),
                    probe_script: Some(self.script.clone()),
                    auto_probe_idle: self.auto_probe_idle,
                    swap_wait: self.swap_wait,
                    settings: self.live_settings.then(|| {
                        let store = SettingsStore::open(&self.paths.config).unwrap();
                        let captured = store.load().ok();
                        let effective = captured
                            .as_ref()
                            .map(|snapshot| snapshot.settings.clone())
                            .unwrap_or_default();
                        SettingsBaseline::new(store, captured, effective)
                    }),
                    ..ServeOptions::default()
                };
                let paths = self.paths.clone();
                let task = tokio::spawn(async move {
                    serve_with_options(paths, options, async {
                        let _ = receiver.await;
                    })
                    .await
                });
                loop {
                    match Client::connect(&self.paths).await {
                        Ok(client) => {
                            self.daemon = Some(Daemon {
                                shutdown: Some(shutdown),
                                task,
                            });
                            return client;
                        }
                        Err(RuntimeError::Io(_)) if !task.is_finished() => {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                        Err(error) if !task.is_finished() => panic!("connect: {error}"),
                        Err(_) => break,
                    }
                }
                let ended = task.await.unwrap();
                assert!(
                    ended
                        .as_ref()
                        .is_err_and(|error| error.to_string().contains("lock")),
                    "the daemon exited before accepting clients: {ended:?}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
    }

    async fn stop(&mut self) {
        let mut daemon = self.daemon.take().unwrap();
        daemon.shutdown.take().unwrap().send(()).unwrap();
        bounded(daemon.task).await.unwrap().unwrap();
    }

    /// End the daemon as a crash does: nothing it would clean up at a stop
    /// runs, so a probe engine is left behind.
    async fn crash(&mut self) {
        let daemon = self.daemon.take().unwrap();
        daemon.task.abort();
        let _ = daemon.task.await;
    }

    fn generations(&self) -> BTreeSet<PathBuf> {
        let Ok(entries) = fs::read_dir(self.paths.state.join("managed-omlx")) else {
            return BTreeSet::new();
        };
        entries
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("generation-")
            })
            .collect()
    }

    /// The generation staged most recently.
    fn newest_generation(&self) -> PathBuf {
        self.generations()
            .into_iter()
            .max_by_key(|path| fs::metadata(path).unwrap().modified().unwrap())
            .expect("a staged generation")
    }

    fn probe_directories(&self) -> Vec<PathBuf> {
        fs::read_dir(self.paths.state.join("managed-omlx"))
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| {
                        path.file_name()
                            .unwrap()
                            .to_str()
                            .unwrap()
                            .starts_with("probe-")
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn session(&self, client: &mut Client) -> Session {
        let environment = crate::EnvironmentStore::open(&self.paths.state)
            .unwrap()
            .save(vec![
                (OsString::from("SHELL"), OsString::from("/bin/sh")),
                (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            ])
            .unwrap();
        let response = ask(
            client,
            ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: self.cwd.to_str().unwrap().into(),
                name: "probe fixture".into(),
                environment: Some(environment),
                tools: None,
            }))),
        )
        .await
        .unwrap();
        let ServerResult::Command(outcome) = response else {
            panic!("expected a command receipt");
        };
        let CommandResult::Session(session) = outcome.result else {
            panic!("expected a session");
        };
        session
    }
}

/// The aliases and context windows a staged generation names, and its
/// sampling defaults.
fn staged(generation: &Path) -> (usize, BTreeSet<u64>, (u64, u64)) {
    let read = |name: &str| {
        serde_json::from_slice::<Value>(&fs::read(generation.join(name)).unwrap()).unwrap()
    };
    let models = read("model_settings.json");
    let models = models["models"].as_object().unwrap().values();
    let aliases = models.clone().count();
    let windows = models
        .map(|model| model["max_context_window"].as_u64().unwrap())
        .collect();
    let sampling = &read("settings.json")["sampling"];
    (
        aliases,
        windows,
        (
            sampling["max_context_window"].as_u64().unwrap(),
            sampling["max_tokens"].as_u64().unwrap(),
        ),
    )
}

async fn ask(client: &mut Client, action: ClientAction) -> Result<ServerResult, ProtocolError> {
    match bounded(client.request(action)).await {
        Ok(result) => Ok(result),
        Err(RuntimeError::Remote(error)) => Err(error),
        Err(error) => panic!("request failed: {error}"),
    }
}

async fn capacity(client: &mut Client, command: CapacityCommand) -> CapacityStatus {
    match ask(client, ClientAction::Capacity(Box::new(command))).await {
        Ok(ServerResult::Capacity(status)) => *status,
        other => panic!("expected capacity status, got {other:?}"),
    }
}

async fn engine(
    client: &mut Client,
    command: EngineCommand,
) -> Result<EngineStatus, ProtocolError> {
    ask(client, ClientAction::Engine(command))
        .await
        .map(|result| {
            let ServerResult::Engine(status) = result else {
                panic!("expected engine status");
            };
            status
        })
}

fn start(start: CapacityStart) -> CapacityCommand {
    CapacityCommand::Start(CapacityProbeRequest {
        start,
        ..CapacityProbeRequest::default()
    })
}

/// The run once `done` holds for it.
async fn run_until(client: &mut Client, done: impl Fn(&CapacityRun) -> bool) -> CapacityRun {
    bounded(async {
        loop {
            if let Some(run) = capacity(client, CapacityCommand::Status).await.run
                && done(&run)
            {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
}

async fn finished(client: &mut Client) -> CapacityRun {
    run_until(client, |run| run.phase.is_finished()).await
}

async fn chat_window(client: &mut Client, session: &Session) -> u64 {
    let Ok(ServerResult::ChatModels(state)) = ask(
        client,
        ClientAction::GetChatModels {
            session_id: session.id,
        },
    )
    .await
    else {
        panic!("expected chat models");
    };
    assert_eq!(state.context_choices.last(), Some(&state.context_limit));
    state.display.context_tokens
}

fn alive(pid: u32) -> bool {
    super::process_identity(pid).is_some()
}

fn begin_turn(session: &Session) -> CommandRequest {
    CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Read notes.txt and report it."),
        from_queue: None,
        supersede: None,
    })
}

fn turn_run(result: Result<ServerResult, ProtocolError>) -> Run {
    let Ok(ServerResult::Command(outcome)) = result else {
        panic!("expected a turn receipt, got {result:?}");
    };
    let CommandResult::Run(run) = outcome.result else {
        panic!("expected a run");
    };
    run
}

async fn get_run(client: &mut Client, id: RunId) -> Run {
    let Ok(ServerResult::Run(run)) = ask(client, ClientAction::GetRun { run_id: id }).await else {
        panic!("expected a run");
    };
    run
}

async fn settled(client: &mut Client, id: RunId) -> Run {
    bounded(async {
        loop {
            let run = get_run(client, id).await;
            if !matches!(run.state, RunState::Running | RunState::Waiting) {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

async fn phase(client: &mut Client, id: RunId) -> Option<TurnPhase> {
    let Ok(ServerResult::TurnPreview(preview)) = ask(
        client,
        ClientAction::GetTurnPreview {
            run_id: id,
            after: None,
        },
    )
    .await
    else {
        panic!("expected a turn preview");
    };
    preview.map(|preview| preview.phase)
}

/// The test's model server, which the mock oMLX forwards inference to.
struct Upstream(TcpListener);

impl Upstream {
    async fn start(harness: &Harness) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        fs::write(
            harness.python.join("upstream"),
            listener.local_addr().unwrap().to_string(),
        )
        .unwrap();
        Self(listener)
    }

    /// The next chat request, answering token counts on the way.
    async fn chat(&self) -> (TcpStream, Value) {
        bounded(async {
            loop {
                let (stream, _) = self.0.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                let mut length = 0;
                loop {
                    line.clear();
                    stream.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let mut stream = stream.into_inner();
                if path == "/v1/tokenize" {
                    reply(
                        &mut stream,
                        "application/json",
                        r#"{"count":1,"tokens":[1]}"#,
                    )
                    .await;
                    continue;
                }
                return (stream, serde_json::from_slice(&body).unwrap());
            }
        })
        .await
    }
}

fn delta(value: Value, finish: Value) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":value,"finish_reason":finish}]})
    )
}

fn tool_call(id: &str, name: &str, arguments: Value) -> String {
    let reply = delta(json!({"content": "I'll read the notes."}), Value::Null);
    let call = delta(
        json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]}),
        json!("tool_calls"),
    );
    reply + &call + "data: [DONE]\n\n"
}

fn answer(text: &str) -> String {
    delta(json!({ "content": text }), json!("stop")) + "data: [DONE]\n\n"
}

async fn reply(stream: &mut TcpStream, content_type: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
}

async fn sse(stream: &mut TcpStream, body: &str) {
    reply(stream, "text/event-stream", body).await;
}

fn has_tool_result(request: &Value) -> bool {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("the tool result survives the probe"))
        })
}

const RESULT_262K: ScriptedResult = ScriptedResult {
    context_tokens: 262_144,
    instances: 1,
};

/// Setup's flow on an idle daemon: the receipt is written, production
/// relaunches with it and records it in `applied.json`, chats see the new
/// limit without a daemon restart, and the history records the change.
#[tokio::test]
async fn an_idle_probe_applies_its_receipt_without_a_daemon_restart() {
    let mut harness = Harness::new(Some(ScriptedResult {
        context_tokens: 524_288,
        instances: 1,
    }));
    harness.script.release();
    let mut client = harness.start().await;
    let session = harness.session(&mut client).await;
    assert_eq!(chat_window(&mut client, &session).await, FALLBACK);
    let first = harness.newest_generation();
    assert_eq!(staged(&first).1, [TWO_COPY_WINDOW].into());
    let row = &chat_model_catalog(&mut client).await.models[0];
    assert_eq!(row.context.as_ref().unwrap().default, FALLBACK);
    assert_eq!(row.context_tokens, TWO_COPY_WINDOW);

    let started = capacity(&mut client, start(CapacityStart::Idle)).await;
    assert_eq!(started.current.as_ref().unwrap().context_tokens, FALLBACK);
    let run = finished(&mut client).await;
    assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
    assert_eq!(run.run_id, started.run.unwrap().run_id);
    assert_eq!(run.before.as_ref().unwrap().context_tokens, FALLBACK);
    assert_eq!(run.after.as_ref().unwrap().context_tokens, 524_288);
    assert!(!run.applies_at_next_start);

    let receipt = harness.receipt().expect("the probe's receipt");
    assert_eq!(receipt.context_tokens, 524_288);
    let generation = harness.newest_generation();
    assert_ne!(generation, first);
    assert_eq!(
        staged(&generation),
        (
            1,
            [FULL_CONTEXT_TOKENS].into(),
            (FULL_CONTEXT_TOKENS, 32_768)
        )
    );
    let applied = read_applied(&harness.paths.state).unwrap().unwrap();
    assert_eq!(applied.receipt_digest, Some(receipt.digest()));
    assert_eq!((applied.context_tokens, applied.instances), (524_288, 1));
    assert_eq!(chat_window(&mut client, &session).await, 524_288);
    let row = &chat_model_catalog(&mut client).await.models[0];
    assert_eq!(row.context.as_ref().unwrap().default, 524_288);
    assert_eq!(row.context_tokens, FULL_CONTEXT_TOKENS);
    let status = capacity(&mut client, CapacityCommand::Status).await;
    assert_eq!(status.current.unwrap().context_tokens, 524_288);
    assert!(
        engine(&mut client, EngineCommand::Status)
            .await
            .unwrap()
            .process_id
            .is_some()
    );
    assert!(harness.probe_directories().is_empty());

    let history = read_capacity_history(&harness.paths.state)
        .unwrap()
        .unwrap();
    let [event] = history.events.as_slice() else {
        panic!("one history entry: {history:?}");
    };
    assert_eq!(event.run_id, run.run_id);
    assert_eq!(event.before.as_ref().unwrap().context_tokens, FALLBACK);
    assert_eq!(event.after.context_tokens, 524_288);

    // The Linux diagnostic must leave a running Mac engine and the last
    // successful probe intact, even when the request arrives over the wire.
    let journal = read_probe_run(&harness.paths.state).unwrap().unwrap();
    let request = CapacityCommand::Overlap {
        start: CapacityStart::Idle,
        wait_seconds: None,
    };
    let refused = ask(&mut client, ClientAction::Capacity(Box::new(request)))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert!(refused.message.contains("Linux x86-64"));
    assert_eq!(harness.newest_generation(), generation);
    assert_eq!(read_probe_run(&harness.paths.state).unwrap(), Some(journal));
    assert_eq!(
        capacity(&mut client, CapacityCommand::Status).await.run,
        status.run
    );
    harness.stop().await;
}

/// `quip probe --dry-run`, then `quip probe --apply RUN`: the dry run
/// leaves production's limits and writes a candidate, an unknown run is
/// refused, and applying the candidate relaunches production with it
/// without measuring again and records it in `applied.json` and the
/// history.
#[tokio::test]
async fn a_dry_run_candidate_applies_later_without_measuring() {
    let mut harness = Harness::new(Some(ScriptedResult {
        context_tokens: 524_288,
        instances: 1,
    }));
    harness.script.release();
    let mut client = harness.start().await;
    let session = harness.session(&mut client).await;
    capacity(
        &mut client,
        CapacityCommand::Start(CapacityProbeRequest {
            start: CapacityStart::Idle,
            dry_run: true,
            ..CapacityProbeRequest::default()
        }),
    )
    .await;
    let dry = finished(&mut client).await;
    assert_eq!(dry.phase, CapacityPhase::Proposed, "{dry:?}");
    assert!(harness.receipt().is_none());
    assert_eq!(chat_window(&mut client, &session).await, FALLBACK);

    let apply = |run_id: &str| {
        ClientAction::Capacity(Box::new(CapacityCommand::Apply(CapacityApplyRequest {
            run_id: run_id.into(),
            start: CapacityStart::Idle,
            wait_seconds: None,
        })))
    };
    let missing = ask(&mut client, apply("no-such-run")).await.unwrap_err();
    assert_eq!(missing.code, ErrorCode::NotFound, "{missing:?}");

    // A measurement now would fail, so the run must not measure.
    harness.script.set_result(None);
    let first = harness.newest_generation();
    let Ok(ServerResult::Capacity(started)) = ask(&mut client, apply(&dry.run_id)).await else {
        panic!("expected the apply run to start");
    };
    let run_id = started.run.unwrap().run_id;
    assert_ne!(run_id, dry.run_id);
    let run = finished(&mut client).await;
    assert_eq!(run.run_id, run_id);
    assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
    assert_eq!(run.before.as_ref().unwrap().context_tokens, FALLBACK);
    assert_eq!(run.after.as_ref().unwrap().context_tokens, 524_288);
    assert_eq!(harness.receipt().unwrap().context_tokens, 524_288);
    let generation = harness.newest_generation();
    assert_ne!(generation, first);
    assert_eq!(staged(&generation).1, [FULL_CONTEXT_TOKENS].into());
    assert_eq!(chat_window(&mut client, &session).await, 524_288);
    let applied = read_applied(&harness.paths.state).unwrap().unwrap();
    assert_eq!(applied.context_tokens, 524_288);
    let history = read_capacity_history(&harness.paths.state)
        .unwrap()
        .unwrap();
    assert_eq!(history.events.last().unwrap().run_id, run_id);
    harness.stop().await;
}

/// A probe that validated PLE SSD offload beside the resident profile left
/// a candidate for it. Once the settings switch to SSD-backed embeddings,
/// which restarts the daemon, applying that candidate is a receipt-only
/// generation switch: production relaunches with the measured ceiling and
/// the daemon is not restarted again. The resident daemon refuses it.
#[tokio::test]
async fn a_measured_offload_alternative_applies_after_the_memory_mode_switch() {
    let mut harness = Harness::new(None);
    let mut offloaded = Harness::plan_in(&harness.paths, &harness.python, None, true)
        .capacity_target()
        .unwrap()
        .profile;
    // This candidate validated a single alias at a larger window.
    offloaded.instances = 1;
    assert!(offloaded.ple_ssd_offload);
    let candidate_id = crate::capacity::alternative_candidate_id("resident-run", true);
    let apply = ClientAction::Capacity(Box::new(CapacityCommand::Apply(CapacityApplyRequest {
        run_id: candidate_id.clone(),
        start: CapacityStart::Idle,
        wait_seconds: None,
    })));

    let mut client = harness.start().await;
    let status = capacity(&mut client, CapacityCommand::Status).await;
    let current = status.current.unwrap();
    assert_eq!(current.memory_mode(), Some(MemoryMode::Resident));
    assert_eq!(status.work, Some(CapacityWork::default()));
    crate::capacity::write_candidate(
        &harness.paths.state,
        &crate::capacity::CapacityCandidate::new(
            candidate_id.clone(),
            CapacityReceipt::new(offloaded.clone(), 917_504, MEASURED_AT, "fixture offload"),
            crate::now_ms(),
        ),
    )
    .unwrap();
    let refused = ask(&mut client, apply.clone()).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict, "{refused:?}");
    harness.stop().await;

    // The settings change restarts the daemon with offload.
    harness.offload = true;
    let mut client = harness.start().await;
    let session = harness.session(&mut client).await;
    let status = capacity(&mut client, CapacityCommand::Status).await;
    assert_eq!(
        status.current.unwrap().memory_mode(),
        Some(MemoryMode::SsdPle)
    );
    assert_eq!(chat_window(&mut client, &session).await, FALLBACK);
    let first = harness.newest_generation();
    let Ok(ServerResult::Capacity(_)) = ask(&mut client, apply).await else {
        panic!("expected the offload candidate to apply");
    };
    let run = finished(&mut client).await;
    assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
    let after = run.after.unwrap();
    assert_eq!(after.context_tokens, 917_504);
    assert_eq!(after.memory, [MemoryMode::SsdPle]);
    assert_ne!(harness.newest_generation(), first);
    // The same connection answers: the daemon did not restart.
    assert_eq!(chat_window(&mut client, &session).await, 917_504);
    assert_eq!(
        crate::capacity::current_receipt(&harness.paths.state, &offloaded)
            .unwrap()
            .context_tokens,
        917_504
    );
    harness.stop().await;
}

/// The candidates a probe that included PLE SSD offload wrote, not ones a
/// test built: the daemon that restarts with offload applies the run's
/// `-ssd-ple` candidate, and the one that restarts resident again applies
/// its `-resident` candidate, each without measuring.
#[tokio::test]
async fn a_probe_written_offload_candidate_applies_after_each_memory_mode_switch() {
    let mut harness = Harness::new(Some(ScriptedResult {
        context_tokens: 524_288,
        instances: 1,
    }));
    harness.script.validate_offload(917_504);
    harness.script.release();
    let mut client = harness.start().await;
    capacity(
        &mut client,
        CapacityCommand::Start(CapacityProbeRequest {
            start: CapacityStart::Idle,
            include_offload: true,
            ..CapacityProbeRequest::default()
        }),
    )
    .await;
    let probed = finished(&mut client).await;
    assert_eq!(probed.phase, CapacityPhase::Applied, "{probed:?}");
    assert_eq!(probed.after.unwrap().context_tokens, 524_288);
    harness.stop().await;
    // Nothing measures from here on.
    harness.script.set_result(None);
    let apply = |offload: bool| {
        ClientAction::Capacity(Box::new(CapacityCommand::Apply(CapacityApplyRequest {
            run_id: crate::capacity::alternative_candidate_id(&probed.run_id, offload),
            start: CapacityStart::Idle,
            wait_seconds: None,
        })))
    };

    for (offload, tokens, mode) in [
        (true, 917_504, MemoryMode::SsdPle),
        (false, 524_288, MemoryMode::Resident),
    ] {
        harness.offload = offload;
        let mut client = harness.start().await;
        let session = harness.session(&mut client).await;
        // The receipt is the other mode's, so this one runs at the fallback.
        assert_eq!(chat_window(&mut client, &session).await, FALLBACK);
        let refused = ask(&mut client, apply(!offload)).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::Conflict, "{refused:?}");
        let Ok(ServerResult::Capacity(_)) = ask(&mut client, apply(offload)).await else {
            panic!("expected the probe's {mode:?} candidate to apply");
        };
        let run = finished(&mut client).await;
        assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
        let after = run.after.unwrap();
        assert_eq!(
            (after.context_tokens, &after.memory[..]),
            (tokens, &[mode][..])
        );
        assert_eq!(chat_window(&mut client, &session).await, tokens);
        harness.stop().await;
    }
}

/// `TurnBoundary` lets a running turn finish, tool call and later request
/// included, while new turns wait behind the barrier; the probe then runs
/// and the waiting turn is accepted afterward.
#[tokio::test]
async fn a_turn_boundary_probe_lets_running_turns_finish_and_holds_new_ones() {
    let mut harness = Harness::new(Some(RESULT_262K));
    let upstream = Upstream::start(&harness).await;
    let mut client = harness.start().await;
    let session = harness.session(&mut client).await;
    let other = harness.session(&mut client).await;
    let running = turn_run(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(begin_turn(&session))),
        )
        .await,
    );
    let (mut stream, request) = upstream.chat().await;
    assert_eq!(request["return_progress"], true);
    // A client planning a probe sees the chat it would wait for.
    let work = capacity(&mut client, CapacityCommand::Status)
        .await
        .work
        .expect("a managed engine's status names the work");
    assert_eq!(
        work.running
            .iter()
            .map(|chat| chat.session_id)
            .collect::<Vec<_>>(),
        [session.id]
    );
    assert!(work.waiting.is_empty(), "{work:?}");

    capacity(&mut client, start(CapacityStart::TurnBoundary)).await;
    run_until(&mut client, |run| run.phase == CapacityPhase::Pending).await;
    // A new turn waits behind the barrier; the client retries it.
    let held = begin_turn(&other);
    let refused = ask(&mut client, ClientAction::StartTurn(Box::new(held.clone()))).await;
    let Err(error) = refused else {
        panic!("a new turn waits during the drain: {refused:?}");
    };
    assert!(is_probe_hold(&error), "{error:?}");
    assert_eq!(
        error.message,
        "a hardware probe is waiting for running work to finish; retry the same command ID"
    );

    // The running turn's tool call and next request go on.
    sse(
        &mut stream,
        &tool_call("read-1", "read", json!({"path": "notes.txt"})),
    )
    .await;
    let (mut stream, second) = upstream.chat().await;
    assert!(has_tool_result(&second));
    assert_eq!(
        capacity(&mut client, CapacityCommand::Status)
            .await
            .run
            .unwrap()
            .phase,
        CapacityPhase::Pending
    );
    sse(&mut stream, &answer("Done.")).await;
    let run = settled(&mut client, running.id).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.reason);

    // The probe starts once the turn has finished, then dispatch reopens.
    let engine_pid = harness.script.measuring().await;
    assert!(alive(engine_pid));
    let refused = ask(&mut client, ClientAction::StartTurn(Box::new(held.clone()))).await;
    let Err(error) = refused else {
        panic!("a new turn waits while the probe measures: {refused:?}");
    };
    assert!(is_probe_hold(&error), "{error:?}");
    assert_eq!(
        error.message,
        "a hardware probe is measuring the engine; retry the same command ID"
    );
    harness.script.release();
    assert_eq!(finished(&mut client).await.phase, CapacityPhase::Applied);
    let accepted = turn_run(ask(&mut client, ClientAction::StartTurn(Box::new(held))).await);
    let (mut stream, request) = upstream.chat().await;
    assert_eq!(request["max_tokens"], 32_768);
    sse(&mut stream, &answer("Done.")).await;
    assert_eq!(
        settled(&mut client, accepted.id).await.state,
        RunState::Completed
    );
    harness.stop().await;
}

async fn goal(client: &mut Client, session: &Session, id: GoalId) -> GoalView {
    let Ok(ServerResult::Goal(Some(view))) = ask(
        client,
        ClientAction::GetGoal {
            session_id: session.id,
            goal_id: Some(id),
        },
    )
    .await
    else {
        panic!("expected a goal view");
    };
    *view
}

/// The goal once its attempt has ended with `status`.
async fn goal_settled(
    client: &mut Client,
    session: &Session,
    id: GoalId,
    status: GoalStatusKind,
) -> GoalView {
    bounded(async {
        loop {
            let view = goal(client, session, id).await;
            if view.record.checkpoint.status == status && view.record.checkpoint.attempt.is_none() {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

/// A goal's running attempt is a running turn to `TurnBoundary`: it
/// finishes, and the continuation that comes due during the probe is not
/// claimed until the probe ends. Nothing is revoked, and the held time is
/// not charged as an attempt without progress.
#[tokio::test]
async fn a_turn_boundary_probe_holds_goal_continuations_without_charging_them() {
    let mut harness = Harness::new(Some(RESULT_262K));
    let upstream = Upstream::start(&harness).await;
    let mut client = harness.start().await;
    let session = harness.session(&mut client).await;
    let request = GoalRequest {
        id: CommandId::new(),
        session_id: session.id,
        command: GoalUserCommand::Create {
            spec: GoalSpec {
                objective: "Summarize notes.txt.".into(),
                criteria: vec!["Cover the fixture's result.".into()],
            },
        },
    };
    let id = GoalId(request.id.0);
    let Ok(ServerResult::GoalCommand(_)) =
        ask(&mut client, ClientAction::GoalCommand(Box::new(request))).await
    else {
        panic!("expected a goal receipt");
    };
    let (mut stream, first) = upstream.chat().await;
    assert!(first.to_string().contains("Cover the fixture's result."));

    capacity(&mut client, start(CapacityStart::TurnBoundary)).await;
    run_until(&mut client, |run| run.phase == CapacityPhase::Pending).await;
    sse(&mut stream, &answer("All done.")).await;
    let waiting = goal_settled(&mut client, &session, id, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 1);
    let due = waiting.work_items[0].eligible_at.expect("a retry time");

    // The probe runs once the attempt has ended; the continuation comes due
    // while it measures and stays unclaimed.
    harness.script.measuring().await;
    while crate::now_ms() <= due {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let held = goal(&mut client, &session, id).await;
    assert!(held.record.checkpoint.attempt.is_none(), "{held:?}");
    assert_eq!(held.record.checkpoint.status, GoalStatusKind::Waiting);
    assert_eq!(held.work_items[0].consecutive_unchanged, 1);

    harness.script.release();
    assert_eq!(finished(&mut client).await.phase, CapacityPhase::Applied);
    let (mut stream, continuation) = upstream.chat().await;
    assert_eq!(continuation["max_tokens"], 32_768);
    sse(&mut stream, &answer("The work is finished.")).await;
    let waiting = goal_settled(&mut client, &session, id, GoalStatusKind::Waiting).await;
    assert_eq!(waiting.work_items[0].consecutive_unchanged, 2);
    harness.stop().await;
}

/// `RequestBoundary` takes the engine at once: a running turn's next
/// request waits as `WaitingForModel`. If the window shrinks, the user
/// must accept the new size before the same run continues with its tool
/// result. A turn cancelled while it waits pauses.
#[tokio::test]
async fn a_request_boundary_probe_holds_the_next_request_until_production_is_back() {
    // Three copies leave less than the old Auto size for each alias.
    // A smaller recommendation alone would still allow the current chat.
    let mut harness = Harness::new(Some(ScriptedResult {
        context_tokens: 131_072,
        instances: 3,
    }));
    let upstream = Upstream::start(&harness).await;
    let mut client = harness.start().await;
    let session = harness.session(&mut client).await;
    let other = harness.session(&mut client).await;
    let running = turn_run(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(begin_turn(&session))),
        )
        .await,
    );
    let (mut stream, first) = upstream.chat().await;
    assert_eq!(first["max_tokens"], 32_768);

    capacity(&mut client, start(CapacityStart::RequestBoundary)).await;
    // The request in flight finishes before production stops.
    sse(
        &mut stream,
        &tool_call("read-1", "read", json!({"path": "notes.txt"})),
    )
    .await;
    harness.script.measuring().await;
    bounded(async {
        while phase(&mut client, running.id).await != Some(TurnPhase::WaitingForModel) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let status = engine(&mut client, EngineCommand::Status).await.unwrap();
    assert_eq!(status.process_id, None);
    assert_eq!(status.probe.unwrap().phase, CapacityPhase::Measuring);

    // A second turn that is cancelled while it waits pauses.
    let cancelled = turn_run(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(begin_turn(&other))),
        )
        .await,
    );
    bounded(async {
        while phase(&mut client, cancelled.id).await != Some(TurnPhase::WaitingForModel) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    ask(
        &mut client,
        ClientAction::CancelTurn(Box::new(CommandRequest::new(Command::RequestRunPause {
            lease: cancelled.lease(),
        }))),
    )
    .await
    .unwrap();
    let paused = settled(&mut client, cancelled.id).await;
    assert_eq!(paused.state, RunState::Paused, "{:?}", paused.reason);

    harness.script.release();
    assert_eq!(finished(&mut client).await.phase, CapacityPhase::Applied);
    let blocked = settled(&mut client, running.id).await;
    let offer = ContextReduction::from_run(&blocked).expect("a smaller window needs consent");
    assert_eq!((offer.requested, offer.suggested), (FALLBACK, 131_072));
    let Ok(ServerResult::ChatModels(saved)) = ask(
        &mut client,
        ClientAction::SetChatModels(ChatModelUpdate {
            session_id: session.id,
            expected_revision: offer.revision,
            change: ChatModelChange::Context(Some(offer.suggested)),
        }),
    )
    .await
    else {
        panic!("expected the accepted context to be saved");
    };
    assert_eq!(saved.display.context_tokens, offer.suggested);
    assert!(saved.preferences.revision > offer.revision);
    let resumed = turn_run(
        ask(
            &mut client,
            ClientAction::ResumeTurn(Box::new(CommandRequest::new(Command::ResumeRun {
                run_id: blocked.id,
                expected_epoch: blocked.epoch,
            }))),
        )
        .await,
    );
    assert_eq!(resumed.id, running.id);
    let (mut stream, second) = upstream.chat().await;
    assert!(has_tool_result(&second));
    assert_eq!(second["max_tokens"], 16_384);
    sse(&mut stream, &answer("Done.")).await;
    let run = settled(&mut client, running.id).await;
    assert_eq!(run.state, RunState::Completed, "{:?}", run.reason);
    assert_eq!(chat_window(&mut client, &session).await, 131_072);
    harness.stop().await;
}

/// A drain that outlasts the wait defers the run and changes nothing; a
/// second start or an apply meanwhile is refused and names the run that is
/// pending.
#[tokio::test]
async fn a_probe_that_cannot_drain_defers_and_a_second_start_is_refused() {
    let mut harness = Harness::new(Some(RESULT_262K));
    harness.script.release();
    let upstream = Upstream::start(&harness).await;
    let mut client = harness.start().await;
    let session = harness.session(&mut client).await;
    let running = turn_run(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(begin_turn(&session))),
        )
        .await,
    );
    let (mut stream, _) = upstream.chat().await;
    let process = engine(&mut client, EngineCommand::Status)
        .await
        .unwrap()
        .process_id;
    let generations = harness.generations();

    let first = capacity(
        &mut client,
        CapacityCommand::Start(CapacityProbeRequest {
            wait_seconds: Some(1),
            ..CapacityProbeRequest::default()
        }),
    )
    .await
    .run
    .unwrap();
    // A second start, or a candidate's apply, is refused as busy and names
    // the running run, which a status reports.
    for command in [
        start(CapacityStart::Idle),
        CapacityCommand::Apply(CapacityApplyRequest {
            run_id: "candidate".into(),
            ..CapacityApplyRequest::default()
        }),
    ] {
        let refused = ask(&mut client, ClientAction::Capacity(Box::new(command)))
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::Busy);
        assert!(
            refused.message.contains(&format!("(run {})", first.run_id)),
            "{}",
            refused.message
        );
    }
    let second = capacity(&mut client, CapacityCommand::Status)
        .await
        .run
        .unwrap();
    assert_eq!(second.run_id, first.run_id);

    let run = finished(&mut client).await;
    assert_eq!(run.phase, CapacityPhase::Deferred, "{run:?}");
    assert_eq!(run.deferred.as_deref(), Some("busy"));
    assert!(harness.receipt().is_none());
    assert_eq!(harness.generations(), generations);
    assert_eq!(
        engine(&mut client, EngineCommand::Status)
            .await
            .unwrap()
            .process_id,
        process
    );
    sse(&mut stream, &answer("Done.")).await;
    assert_eq!(
        settled(&mut client, running.id).await.state,
        RunState::Completed
    );
    harness.stop().await;
}

#[tokio::test]
async fn a_saved_plan_cannot_change_while_waiting_or_measuring() {
    use crate::capacity::elastic::CapacityPlanSettings;
    let mut harness = Harness::new(Some(RESULT_262K));
    harness.initialize().await;
    harness.measure(1, 524_288);
    let previous = harness.receipt().unwrap();
    let store = SettingsStore::open(&harness.paths.config).unwrap();
    let managed = ManagedOmlxSettings::new(harness.python.join("python"));
    let model = managed.model.clone();
    let mut settings = Settings {
        execution: ExecutionSettings::ManagedOmlx(managed),
        ..Settings::default()
    };
    settings.capacity.plan = Some(CapacityPlanSettings::rows(2, 65_536));
    let saved = store.initialize(settings.clone()).unwrap();
    let command = |stamp: &crate::SettingsStamp, count| CapacityCommand::ProbePlan {
        revision: stamp.revision,
        digest: stamp.digest.clone(),
        model: model.clone(),
        sequences: count,
        window_tokens: 65_536,
    };
    harness.live_settings = true;
    let upstream = Upstream::start(&harness).await;
    let mut client = harness.start().await;
    let session = harness.session(&mut client).await;
    let original = engine(&mut client, EngineCommand::Status).await.unwrap();
    let wrong = command(&saved.stamp, 4);
    let error = ask(&mut client, ClientAction::Capacity(Box::new(wrong)))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);

    // Keep an ordinary request open until a different plan is saved.
    let running = turn_run(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(begin_turn(&session))),
        )
        .await,
    );
    let (mut stream, _) = upstream.chat().await;
    capacity(&mut client, command(&saved.stamp, 2)).await;
    run_until(&mut client, |run| run.phase == CapacityPhase::Pending).await;
    settings.capacity.plan = Some(CapacityPlanSettings::rows(4, 65_536));
    let edited = store.update(&saved.stamp, settings.clone()).unwrap();
    sse(&mut stream, &answer("Done.")).await;
    assert_eq!(
        settled(&mut client, running.id).await.state,
        RunState::Completed
    );
    let refused = finished(&mut client).await;
    assert_eq!(refused.phase, CapacityPhase::Deferred, "{refused:?}");
    assert!(
        refused
            .detail
            .as_deref()
            .unwrap()
            .contains("saved Mac capacity plan")
    );
    let unchanged = engine(&mut client, EngineCommand::Status).await.unwrap();
    assert_eq!(unchanged.process_id, original.process_id);
    assert_eq!(harness.receipt(), Some(previous.clone()));
    let stale = command(&saved.stamp, 2);
    let error = ask(&mut client, ClientAction::Capacity(Box::new(stale)))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);

    // If the selection disappears after the trial starts, the result
    // cannot replace the old measurement or turn into an ordinary run.
    capacity(&mut client, command(&edited.stamp, 4)).await;
    let pid = bounded(harness.script.measuring()).await;
    settings.capacity.plan = None;
    store.update(&edited.stamp, settings).unwrap();
    harness.script.release();
    let rejected = finished(&mut client).await;
    assert_eq!(rejected.phase, CapacityPhase::Failed, "{rejected:?}");
    assert!(
        rejected
            .detail
            .as_deref()
            .unwrap()
            .contains("saved Mac capacity plan")
    );
    assert_eq!(harness.receipt(), Some(previous));
    assert!(!alive(pid));
    assert_eq!(chat_window(&mut client, &session).await, 524_288);
    harness.stop().await;
}

#[tokio::test]
async fn a_new_fixed_plan_during_automatic_relaunch_rolls_back_the_measurement() {
    let mut harness = Harness::new(Some(RESULT_262K));
    harness.initialize().await;
    harness.measure(1, 524_288);
    let previous = harness.receipt().unwrap();
    let store = SettingsStore::open(&harness.paths.config).unwrap();
    let managed = ManagedOmlxSettings::new(harness.python.join("python"));
    let model = managed.model.clone();
    let mut settings = Settings {
        execution: ExecutionSettings::ManagedOmlx(managed),
        ..Settings::default()
    };
    let saved = store.initialize(settings.clone()).unwrap();
    harness.live_settings = true;
    let mut client = harness.start().await;
    harness.script.hold_launch();
    harness.script.release();
    let command = CapacityCommand::ProbeAutomaticMac {
        revision: saved.stamp.revision,
        digest: saved.stamp.digest.clone(),
        model,
    };
    capacity(&mut client, command.clone()).await;
    bounded(harness.script.launch_held()).await;
    assert_ne!(harness.receipt(), Some(previous.clone()));
    settings.capacity.plan = Some(crate::capacity::elastic::CapacityPlanSettings::rows(
        2, 65_536,
    ));
    store.update(&saved.stamp, settings).unwrap();
    harness.script.let_launch();
    let refused = finished(&mut client).await;
    assert_eq!(refused.phase, CapacityPhase::Failed, "{refused:?}");
    assert!(
        refused
            .detail
            .as_deref()
            .unwrap()
            .contains("previous limits are restored")
    );
    assert_eq!(harness.receipt(), Some(previous));
    assert_eq!(
        staged(&harness.newest_generation()).1,
        [FULL_CONTEXT_TOKENS].into()
    );
    let error = ask(&mut client, ClientAction::Capacity(Box::new(command)))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Conflict);
    harness.stop().await;
}

/// Save the exact model and plan the daemon will be asked to check.
fn save_mac_probe(harness: &mut Harness, rows: Option<(u8, u64)>) -> CapacityCommand {
    use crate::capacity::elastic::CapacityPlanSettings;
    let managed = ManagedOmlxSettings::new(harness.python.join("python"));
    let model = managed.model.clone();
    let mut settings = Settings {
        execution: ExecutionSettings::ManagedOmlx(managed),
        ..Settings::default()
    };
    settings.capacity.plan = rows.map(|(count, window)| CapacityPlanSettings::rows(count, window));
    let store = SettingsStore::open(&harness.paths.config).unwrap();
    let crate::SettingsStamp { revision, digest } = store.initialize(settings).unwrap().stamp;
    harness.live_settings = true;
    match rows {
        Some((sequences, window_tokens)) => CapacityCommand::ProbePlan {
            revision,
            digest,
            model,
            sequences,
            window_tokens,
        },
        None => CapacityCommand::ProbeAutomaticMac {
            revision,
            digest,
            model,
        },
    }
}

/// A different measurement can have identical limits and model. The
/// accepted launch and the run must refer to the same base receipt.
#[tokio::test]
async fn a_saved_mac_probe_publishes_only_its_own_measurement() {
    use crate::capacity::elastic::rows_check;
    for rows in [None, Some((4, 131_072))] {
        for (replaced, saving) in [(false, false), (true, false), (false, true)] {
            let mut harness = Harness::new(Some(ScriptedResult {
                context_tokens: 729_088,
                instances: 1,
            }));
            harness.initialize().await;
            harness.measure(1, 524_288);
            let previous = harness.receipt().unwrap();
            let command = save_mac_probe(&mut harness, rows);
            let mut client = harness.start().await;
            harness.script.hold_launch();
            harness.script.release();
            let started = capacity(&mut client, command).await.run.unwrap();
            bounded(harness.script.launch_held()).await;
            let state = &harness.paths.state;
            let candidate = read_probe_run(state).unwrap().unwrap().candidate.unwrap();
            assert_eq!(candidate.context_tokens, 729_088);
            assert_eq!(harness.receipt().as_ref(), Some(&candidate));

            let mut current = candidate.clone();
            if replaced {
                current.measured_at_ms += 1;
                write_receipt(state, &current).unwrap();
            }
            // Scripted measurements produce only the base receipt. Give
            // the selected base a matching, valid four-row check, so even
            // a competing measurement can launch the requested layout.
            if rows.is_some() {
                rows_check::save_fixture(state, &current);
            }
            // A cooperating writer can take the settings lock while
            // the new engine starts. Never wait for it or publish over it.
            let store = SettingsStore::open(&harness.paths.config).unwrap();
            let writer = saving.then(|| store.lock_activation().unwrap());
            harness.script.let_launch();
            let run = finished(&mut client).await;
            drop(writer);
            assert_eq!(run.run_id, started.run_id);
            if saving {
                assert_eq!(run.phase, CapacityPhase::Failed, "{run:?}");
                assert!(run.after.is_none());
                assert!(
                    run.detail
                        .as_deref()
                        .unwrap()
                        .contains("Settings are being saved")
                );
                assert_eq!(harness.receipt(), Some(previous));
                assert!(
                    read_capacity_history(state)
                        .unwrap()
                        .unwrap_or_default()
                        .events
                        .is_empty()
                );
                harness.stop().await;
                continue;
            }
            assert_eq!(harness.receipt().as_ref(), Some(&current));
            let applied = read_applied(state).unwrap().unwrap();
            let window = rows.map_or(current.context_tokens, |(_, window)| window);
            assert_eq!(applied.context_tokens, window);
            if rows.is_some() {
                assert!(rows_check::applied_to(state, &current, &applied));
            } else {
                assert_eq!(applied.receipt_digest, Some(current.digest()));
            }
            let history = read_capacity_history(state).unwrap().unwrap_or_default();
            if replaced {
                assert_eq!(run.phase, CapacityPhase::Failed, "{run:?}");
                assert!(run.after.is_none());
                assert!(history.events.is_empty());
                assert!(run.detail.as_deref().unwrap().contains("left untouched"));
            } else {
                assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
                assert_eq!(run.after.unwrap().context_tokens, window);
                assert_eq!(history.events.len(), 1);
                assert_eq!(history.events[0].run_id, run.run_id);
            }
            harness.stop().await;
        }
    }
}

/// A stopped engine can preview an ordinary measurement. A scripted
/// measurement without a matching rows check cannot authorize a fixed
/// plan, even when the ordinary ceiling would leave plenty of room.
#[tokio::test]
async fn a_stopped_mac_probe_cannot_substitute_ordinary_capacity_for_fixed_rows() {
    for rows in [None, Some((4, 131_072))] {
        let mut harness = Harness::new(Some(ScriptedResult {
            context_tokens: 729_088,
            instances: 1,
        }));
        harness.initialize().await;
        harness.measure(1, 524_288);
        let previous = harness.receipt().unwrap();
        harness.inhibit();
        let command = save_mac_probe(&mut harness, rows);
        let mut client = harness.start().await;
        let state = &harness.paths.state;
        let generations = harness.generations();
        let applied = read_applied(state).unwrap();
        harness.script.release();
        capacity(&mut client, command).await;
        let run = finished(&mut client).await;
        let candidate = read_probe_run(state).unwrap().unwrap().candidate.unwrap();
        assert_eq!(candidate.context_tokens, 729_088);
        assert_eq!(read_applied(state).unwrap(), applied);
        assert_eq!(harness.generations(), generations);
        let status = engine(&mut client, EngineCommand::Status).await.unwrap();
        assert!(status.inhibited);
        assert!(status.process_id.is_none());
        let history = read_capacity_history(state).unwrap().unwrap_or_default();
        let expected = if rows.is_some() {
            assert_eq!(run.phase, CapacityPhase::Failed, "{run:?}");
            assert!(!run.applies_at_next_start);
            assert!(run.after.is_none());
            assert!(history.events.is_empty());
            previous
        } else {
            assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
            assert!(run.applies_at_next_start);
            assert_eq!(run.after.unwrap().context_tokens, candidate.context_tokens);
            assert_eq!(history.events.len(), 1);
            assert!(history.events[0].applies_at_next_start);
            candidate
        };
        assert_eq!(harness.receipt().as_ref(), Some(&expected));
        let shown = capacity(&mut client, CapacityCommand::Status).await;
        assert_eq!(
            shown.current.unwrap().context_tokens,
            expected.context_tokens
        );
        engine(&mut client, EngineCommand::Start).await.unwrap();
        let launched = read_applied(state).unwrap().unwrap();
        assert_eq!(launched.receipt_digest, Some(expected.digest()));
        harness.stop().await;
    }
}

/// Cancelling a pending or measuring probe, or a measurement that fails,
/// keeps the receipt that was in place and brings production back with
/// it; the probe engine's process group is gone.
#[tokio::test]
async fn an_ended_probe_restores_the_old_receipt_and_production() {
    let mut harness = Harness::new(Some(RESULT_262K));
    harness.initialize().await;
    harness.measure(1, 524_288);
    let previous = harness.receipt().unwrap();
    let upstream = Upstream::start(&harness).await;
    let mut client = harness.start().await;
    let session = harness.session(&mut client).await;

    // Pending.
    let running = turn_run(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(begin_turn(&session))),
        )
        .await,
    );
    let (mut stream, _) = upstream.chat().await;
    capacity(&mut client, start(CapacityStart::TurnBoundary)).await;
    let pending = run_until(&mut client, |run| run.phase == CapacityPhase::Pending).await;
    let cancel = CapacityCommand::CancelObserved {
        run_id: pending.run_id,
    };
    capacity(&mut client, cancel.clone()).await;
    assert_eq!(finished(&mut client).await.phase, CapacityPhase::Cancelled);
    let stale = ask(&mut client, ClientAction::Capacity(Box::new(cancel)))
        .await
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::Conflict);
    sse(&mut stream, &answer("Done.")).await;
    settled(&mut client, running.id).await;

    // Measuring.
    capacity(&mut client, start(CapacityStart::Idle)).await;
    let pid = harness.script.measuring().await;
    let measuring = engine(&mut client, EngineCommand::Status).await.unwrap();
    assert_eq!(measuring.probe.unwrap().phase, CapacityPhase::Measuring);
    assert_eq!(
        read_probe_run(&harness.paths.state)
            .unwrap()
            .unwrap()
            .engine
            .unwrap()
            .pid,
        pid
    );
    let active = capacity(&mut client, CapacityCommand::Status).await;
    capacity(
        &mut client,
        CapacityCommand::CancelRun {
            model: active.probe_model.unwrap(),
            run_id: active.run.unwrap().run_id,
        },
    )
    .await;
    let run = finished(&mut client).await;
    assert_eq!(run.phase, CapacityPhase::Cancelled, "{run:?}");
    assert!(!alive(pid));

    // A failed measurement.
    harness.script.set_result(None);
    harness.script.release();
    capacity(&mut client, start(CapacityStart::Idle)).await;
    assert_eq!(finished(&mut client).await.phase, CapacityPhase::Failed);

    assert_eq!(harness.receipt(), Some(previous));
    assert_eq!(
        staged(&harness.newest_generation()).1,
        [FULL_CONTEXT_TOKENS].into()
    );
    assert_eq!(chat_window(&mut client, &session).await, 524_288);
    assert!(
        engine(&mut client, EngineCommand::Status)
            .await
            .unwrap()
            .process_id
            .is_some()
    );
    assert!(harness.probe_directories().is_empty());
    harness.stop().await;
}

/// Earlier releases always saved `instances = 1`, which pins one instance,
/// so a probe under that pin measures one even when its report recommends
/// two. Once `quip probe --unpin` removes the key through the settings
/// transaction, the daemon that transaction starts resolves the same
/// measurement under the automatic policy: one instance at the measured
/// ceiling, until a full probe measures and applies the recommended two.
#[tokio::test]
async fn a_daemon_without_the_historical_instances_pin_keeps_the_measured_count_until_a_probe() {
    let mut harness = Harness::new(Some(ScriptedResult {
        context_tokens: 557_056,
        instances: 2,
    }));
    harness.script.release();
    harness.instances = std::num::NonZeroU32::new(1);
    harness.initialize().await;
    harness.measure(1, 573_440);
    let mut client = harness.start().await;
    let pinned = capacity(&mut client, CapacityCommand::Status)
        .await
        .current
        .unwrap();
    assert_eq!((pinned.context_tokens, pinned.instances), (573_440, 1));
    assert_eq!(staged(&harness.newest_generation()).0, 1);
    drop(client);
    harness.stop().await;

    harness.instances = None;
    let mut client = harness.start().await;
    let unpinned = capacity(&mut client, CapacityCommand::Status)
        .await
        .current
        .unwrap();
    assert_eq!((unpinned.context_tokens, unpinned.instances), (573_440, 1));
    assert!(unpinned.automatic);
    let (aliases, windows, _) = staged(&harness.newest_generation());
    assert_eq!((aliases, windows), (1, [FULL_CONTEXT_TOKENS].into()));

    capacity(&mut client, start(CapacityStart::Idle)).await;
    let run = finished(&mut client).await;
    assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
    let after = run.after.unwrap();
    assert_eq!((after.context_tokens, after.instances), (557_056, 2));
    let (aliases, windows, _) = staged(&harness.newest_generation());
    assert_eq!((aliases, windows), (2, [TWO_COPY_WINDOW].into()));
    harness.stop().await;
}

/// A receipt-only apply that changes the automatic instance count from one
/// to two stages two aliases. A launch that fails with the new receipt puts
/// the previous one back and relaunches with its count: one slot after a
/// failed change to two, two after a failed change back to one.
#[tokio::test]
async fn an_instance_count_change_applies_and_a_failed_launch_rolls_back() {
    let mut harness = Harness::new(Some(ScriptedResult {
        context_tokens: 262_144,
        instances: 2,
    }));
    harness.script.release();
    harness.initialize().await;
    harness.measure(1, 262_144);
    let one = harness.receipt().unwrap();
    let mut client = harness.start().await;
    let staged_one = (
        1,
        [FULL_CONTEXT_TOKENS].into(),
        (FULL_CONTEXT_TOKENS, 32_768),
    );
    assert_eq!(staged(&harness.newest_generation()), staged_one);

    // The launch with two instances fails once.
    fs::write(harness.python.join("fail-launches"), "1").unwrap();
    capacity(&mut client, start(CapacityStart::Idle)).await;
    let run = finished(&mut client).await;
    assert_eq!(run.phase, CapacityPhase::Failed, "{run:?}");
    assert!(
        run.detail
            .as_deref()
            .unwrap()
            .contains("previous limits are restored"),
        "{run:?}"
    );
    assert_eq!(harness.receipt(), Some(one));
    assert_eq!(staged(&harness.newest_generation()), staged_one);
    let applied = read_applied(&harness.paths.state).unwrap().unwrap();
    assert_eq!((applied.context_tokens, applied.instances), (262_144, 1));
    assert!(
        engine(&mut client, EngineCommand::Status)
            .await
            .unwrap()
            .process_id
            .is_some()
    );

    capacity(&mut client, start(CapacityStart::Idle)).await;
    let run = finished(&mut client).await;
    assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
    assert_eq!(run.after.unwrap().instances, 2);
    assert_eq!(
        staged(&harness.newest_generation()),
        (2, [TWO_COPY_WINDOW].into(), (TWO_COPY_WINDOW, 32_768))
    );
    let applied = read_applied(&harness.paths.state).unwrap().unwrap();
    assert_eq!(applied.instances, 2);
    let two = harness.receipt().unwrap();

    // The next production launch fails once.
    harness.script.set_result(Some(ScriptedResult {
        context_tokens: 131_072,
        instances: 1,
    }));
    fs::write(harness.python.join("fail-launches"), "1").unwrap();
    capacity(&mut client, start(CapacityStart::Idle)).await;
    let run = finished(&mut client).await;
    assert_eq!(run.phase, CapacityPhase::Failed, "{run:?}");
    assert!(
        run.detail
            .as_deref()
            .unwrap()
            .contains("previous limits are restored"),
        "{run:?}"
    );
    assert_eq!(harness.receipt(), Some(two));
    assert_eq!(
        staged(&harness.newest_generation()),
        (2, [TWO_COPY_WINDOW].into(), (TWO_COPY_WINDOW, 32_768))
    );
    assert!(
        engine(&mut client, EngineCommand::Status)
            .await
            .unwrap()
            .process_id
            .is_some()
    );
    harness.stop().await;
}

#[tokio::test]
async fn a_service_update_waits_for_the_running_probe_to_finish() {
    use crate::lifecycle::{abort_shutdown, lifecycle_status, prepare_shutdown};

    let mut harness = Harness::new(Some(RESULT_262K));
    let mut client = harness.start().await;
    capacity(&mut client, start(CapacityStart::Idle)).await;
    let pid = harness.script.measuring().await;
    bounded(super::script::refuse_update_during_transition(
        &harness.paths,
        &mut client,
    ))
    .await;
    assert!(alive(pid));
    let status = engine(&mut client, EngineCommand::Status).await.unwrap();
    assert_eq!(status.probe.unwrap().phase, CapacityPhase::Measuring);

    harness.script.release();
    assert_eq!(finished(&mut client).await.phase, CapacityPhase::Applied);
    let ticket = ShutdownTicket::new(&lifecycle_status(&mut client).await.unwrap(), false);
    let prepared = bounded(prepare_shutdown(&mut client, &ticket))
        .await
        .unwrap();
    assert_eq!(prepared.operation.unwrap().phase, ShutdownPhase::Prepared);
    bounded(abort_shutdown(&mut client, &ticket)).await.unwrap();
    harness.stop().await;
}

/// `quip engine stop` and `quip stop` during a probe end it within the
/// bound; engine status is answered while it measures.
#[tokio::test]
async fn stopping_the_engine_or_the_daemon_ends_a_probe_within_the_bound() {
    let mut harness = Harness::new(Some(RESULT_262K));
    let mut client = harness.start().await;
    capacity(&mut client, start(CapacityStart::Idle)).await;
    let pid = harness.script.measuring().await;
    let status = engine(&mut client, EngineCommand::Status).await.unwrap();
    assert_eq!(
        status.probe.as_ref().unwrap().phase,
        CapacityPhase::Measuring
    );
    let refused = engine(&mut client, EngineCommand::Restart { force: false })
        .await
        .unwrap_err();
    assert!(refused.message.contains("capacity probe"), "{refused:?}");

    let stopped = tokio::time::timeout(
        Duration::from_secs(30),
        engine(&mut client, EngineCommand::Stop { force: false }),
    )
    .await
    .expect("engine stop within the bound")
    .unwrap();
    assert!(stopped.inhibited);
    assert_eq!(stopped.process_id, None);
    assert!(!alive(pid));
    assert_eq!(finished(&mut client).await.phase, CapacityPhase::Cancelled);
    assert!(harness.receipt().is_none());

    // A daemon stop during the next probe.
    engine(&mut client, EngineCommand::Start).await.unwrap();
    capacity(&mut client, start(CapacityStart::Idle)).await;
    let pid = harness.script.measuring().await;
    let generations = harness.generations();
    let status = crate::lifecycle::lifecycle_status(&mut client)
        .await
        .unwrap();
    let ticket = ShutdownTicket::new(&status, false);
    let prepared = tokio::time::timeout(
        Duration::from_secs(30),
        crate::lifecycle::prepare_shutdown(&mut client, &ticket),
    )
    .await
    .expect("prepare within the bound")
    .unwrap();
    assert_eq!(prepared.operation.unwrap().phase, ShutdownPhase::Prepared);
    assert!(!alive(pid));
    // Production was not relaunched for a daemon that stops.
    assert_eq!(harness.generations(), generations);
    crate::lifecycle::commit_shutdown(&mut client, &ticket)
        .await
        .unwrap();
    let daemon = harness.daemon.take().unwrap();
    bounded(daemon.task).await.unwrap().unwrap();
    assert_eq!(
        read_probe_run(&harness.paths.state).unwrap().unwrap().phase,
        crate::capacity::ProbePhase::Cancelled
    );
}

fn intent(harness: &Harness) -> Option<Vec<u8>> {
    Directory::open(&harness.paths.state)
        .unwrap()
        .unwrap()
        .read(INTENT_FILE, 64)
        .unwrap()
}

/// `quip engine stop` while a probe engine takes long to stop waits for the
/// probe to end, then answers with the engine stopped and inhibited, which
/// a daemon restart keeps. A daemon that stops before the held stop runs
/// still leaves the engine inhibited.
#[tokio::test]
async fn an_engine_stop_outlasting_a_slow_probe_end_still_inhibits_the_engine() {
    let mut harness = Harness::new(Some(RESULT_262K));
    let mut client = harness.start().await;
    capacity(&mut client, start(CapacityStart::Idle)).await;
    let pid = harness.script.measuring().await;
    harness.script.hold_cancel();
    let mut stopper = Client::connect(&harness.paths).await.unwrap();
    let stop =
        tokio::spawn(
            async move { engine(&mut stopper, EngineCommand::Stop { force: false }).await },
        );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!stop.is_finished());
    assert!(alive(pid));
    let status = engine(&mut client, EngineCommand::Status).await.unwrap();
    assert_eq!(status.probe.unwrap().phase, CapacityPhase::Measuring);
    harness.script.let_cancel();
    let stopped = bounded(stop).await.unwrap().unwrap();
    assert!(stopped.inhibited);
    assert_eq!(stopped.process_id, None);
    assert!(!alive(pid));
    assert_eq!(finished(&mut client).await.phase, CapacityPhase::Cancelled);
    assert_eq!(intent(&harness).as_deref(), Some(INHIBITED));
    let generations = harness.generations();
    drop(client);
    harness.stop().await;
    let mut client = harness.start().await;
    assert_eq!(harness.generations(), generations);
    let status = engine(&mut client, EngineCommand::Status).await.unwrap();
    assert_eq!((status.process_id, status.inhibited), (None, true));

    // The daemon stops while `quip engine stop` waits for the probe.
    engine(&mut client, EngineCommand::Start).await.unwrap();
    assert_eq!(
        intent(&harness).as_deref(),
        Some(b"enabled-v1\n".as_slice())
    );
    capacity(&mut client, start(CapacityStart::Idle)).await;
    let pid = harness.script.measuring().await;
    harness.script.hold_cancel();
    let mut stopper = Client::connect(&harness.paths).await.unwrap();
    let stop = tokio::spawn(async move {
        stopper
            .request(ClientAction::Engine(EngineCommand::Stop { force: false }))
            .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!stop.is_finished());
    let script = harness.script.clone();
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        script.let_cancel();
    });
    drop(client);
    harness.stop().await;
    release.await.unwrap();
    assert!(bounded(stop).await.unwrap().is_err());
    assert!(!alive(pid));
    assert_eq!(intent(&harness).as_deref(), Some(INHIBITED));
    let generations = harness.generations();
    let mut client = harness.start().await;
    assert_eq!(harness.generations(), generations);
    let status = engine(&mut client, EngineCommand::Status).await.unwrap();
    assert_eq!((status.process_id, status.inhibited), (None, true));
    harness.stop().await;
}

/// The capacity status once the last run's detail says `text`, asking
/// again while an engine transition answers busy.
async fn run_saying(client: &mut Client, text: &str) -> CapacityRun {
    bounded(async {
        loop {
            let status = ask(
                client,
                ClientAction::Capacity(Box::new(CapacityCommand::Status)),
            )
            .await;
            if let Ok(ServerResult::Capacity(status)) = status
                && let Some(run) = status.run
                && run
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains(text))
            {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
}

/// A probe that left production stopped for a daemon stop, which was then
/// aborted, starts production once. A launch that fails is not tried
/// again: engine and lifecycle commands are answered, the run says to run
/// `quip engine start`, and that starts production.
#[tokio::test]
async fn production_left_stopped_for_an_aborted_daemon_stop_is_relaunched_once() {
    let mut harness = Harness::new(Some(RESULT_262K));
    let mut client = harness.start().await;
    capacity(&mut client, start(CapacityStart::Idle)).await;
    let pid = harness.script.measuring().await;
    let generations = harness.generations();
    let status = crate::lifecycle::lifecycle_status(&mut client)
        .await
        .unwrap();
    let ticket = ShutdownTicket::new(&status, false);
    let prepared = crate::lifecycle::prepare_shutdown(&mut client, &ticket)
        .await
        .unwrap();
    assert_eq!(prepared.operation.unwrap().phase, ShutdownPhase::Prepared);
    assert!(!alive(pid));
    assert_eq!(harness.generations(), generations);

    // Every launch from here on fails.
    let failures = harness.python.join("fail-launches");
    fs::write(&failures, "1000").unwrap();
    crate::lifecycle::abort_shutdown(&mut client, &ticket)
        .await
        .unwrap();
    let run = run_saying(&mut client, "production did not relaunch").await;
    assert_eq!(run.phase, CapacityPhase::Cancelled, "{run:?}");
    assert!(
        run.detail
            .as_deref()
            .unwrap()
            .ends_with("Run `quip engine start` to retry"),
        "{run:?}"
    );
    // A failing launch is quick, so a retry loop would have run by now.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fs::read_to_string(&failures).unwrap(), "999");
    assert_eq!(harness.generations().len(), generations.len() + 1);
    let status = engine(&mut client, EngineCommand::Status).await.unwrap();
    assert_eq!((status.process_id, status.inhibited), (None, false));
    let status = crate::lifecycle::lifecycle_status(&mut client)
        .await
        .unwrap();
    let ticket = ShutdownTicket::new(&status, false);
    crate::lifecycle::prepare_shutdown(&mut client, &ticket)
        .await
        .unwrap();
    crate::lifecycle::abort_shutdown(&mut client, &ticket)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fs::read_to_string(&failures).unwrap(), "999");

    fs::write(&failures, "0").unwrap();
    let started = engine(&mut client, EngineCommand::Start).await.unwrap();
    assert!(started.process_id.is_some());
    harness.stop().await;
}

/// A daemon that dies while measuring or applying leaves its probe engine
/// and record; the next start stops the engine by identity, takes the
/// lease back, restores the previous receipt and launches production.
#[tokio::test]
async fn a_daemon_that_died_during_a_probe_recovers_at_its_next_start() {
    let mut harness = Harness::new(Some(RESULT_262K));
    harness.initialize().await;
    harness.measure(1, 524_288);
    let previous = harness.receipt().unwrap();
    let mut client = harness.start().await;

    // Measuring.
    capacity(&mut client, start(CapacityStart::Idle)).await;
    let orphan = harness.script.measuring().await;
    drop(client);
    harness.crash().await;
    assert!(alive(orphan), "a crash leaves the probe engine running");
    assert_eq!(
        read_probe_run(&harness.paths.state).unwrap().unwrap().phase,
        crate::capacity::ProbePhase::Measuring
    );
    let mut client = harness.start().await;
    assert!(!alive(orphan));
    let run = capacity(&mut client, CapacityCommand::Status)
        .await
        .run
        .unwrap();
    assert_eq!(run.phase, CapacityPhase::Interrupted);
    assert_eq!(harness.receipt(), Some(previous.clone()));
    assert!(
        engine(&mut client, EngineCommand::Status)
            .await
            .unwrap()
            .process_id
            .is_some()
    );
    assert_eq!(
        staged(&harness.newest_generation()).1,
        [FULL_CONTEXT_TOKENS].into()
    );

    // Applying, before production launched with the new receipt.
    harness.script.release();
    harness.script.hold_launch();
    capacity(&mut client, start(CapacityStart::Idle)).await;
    bounded(harness.script.launch_held()).await;
    assert_eq!(harness.receipt().unwrap().context_tokens, 262_144);
    drop(client);
    harness.crash().await;
    harness.script.let_launch();
    assert_eq!(
        read_probe_run(&harness.paths.state).unwrap().unwrap().phase,
        crate::capacity::ProbePhase::Applying
    );
    let mut client = harness.start().await;
    assert_eq!(harness.receipt(), Some(previous));
    let run = capacity(&mut client, CapacityCommand::Status)
        .await
        .run
        .unwrap();
    assert_eq!(run.phase, CapacityPhase::Interrupted);
    assert_eq!(
        staged(&harness.newest_generation()).1,
        [FULL_CONTEXT_TOKENS].into()
    );
    assert!(harness.probe_directories().is_empty());
    harness.stop().await;
}

/// With no probe running, a run record left in a running phase, as when
/// its end could not be written, is reported as interrupted, so a client
/// does not follow it as running.
#[tokio::test]
async fn an_unfinished_run_record_without_a_probe_reads_as_interrupted() {
    let mut harness = Harness::new(None);
    harness.initialize().await;
    let mut client = harness.start().await;
    let now = crate::now_ms();
    crate::capacity::write_probe_run(
        &harness.paths.state,
        &crate::capacity::ProbeRun {
            schema_version: crate::capacity::CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: "left-measuring".into(),
            phase: crate::capacity::ProbePhase::Measuring,
            backend: harness.profile.backend.clone(),
            model: harness.profile.model.clone(),
            started_at_ms: now,
            updated_at_ms: now,
            engine: None,
            previous_receipt: None,
            candidate: None,
            detail: None,
            measurements: None,
        },
    )
    .unwrap();
    let run = capacity(&mut client, CapacityCommand::Status)
        .await
        .run
        .unwrap();
    assert_eq!(run.run_id, "left-measuring");
    assert_eq!(run.phase, CapacityPhase::Interrupted);
    assert_eq!(
        run.detail.as_deref(),
        Some("the probe ended without recording how; none is running")
    );
    harness.stop().await;
}

/// While `quip engine stop` holds the engine, an explicit probe measures,
/// writes its receipt and leaves production stopped; `quip engine start`
/// launches with it. Setup's probe is refused.
#[tokio::test]
async fn an_inhibited_engine_measures_and_applies_at_the_next_engine_start() {
    let mut harness = Harness::new(Some(RESULT_262K));
    harness.script.release();
    harness.initialize().await;
    harness.inhibit();
    let generations = harness.generations();
    let applied = read_applied(&harness.paths.state).unwrap();
    let mut client = harness.start().await;
    assert_eq!(harness.generations(), generations);

    let setup = ask(
        &mut client,
        ClientAction::Capacity(Box::new(CapacityCommand::Start(CapacityProbeRequest {
            trigger: CapacityTrigger::Setup,
            ..CapacityProbeRequest::default()
        }))),
    )
    .await
    .unwrap_err();
    assert_eq!(setup.code, ErrorCode::Conflict);

    capacity(&mut client, start(CapacityStart::Idle)).await;
    let run = finished(&mut client).await;
    assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
    assert!(run.applies_at_next_start);
    assert!(
        run.detail
            .as_deref()
            .unwrap()
            .contains("Applied at next engine start (engine stopped by quip engine stop)."),
        "{run:?}"
    );
    assert_eq!(harness.generations(), generations);
    assert_eq!(read_applied(&harness.paths.state).unwrap(), applied);
    let status = engine(&mut client, EngineCommand::Status).await.unwrap();
    assert!(status.inhibited);
    assert_eq!(
        capacity(&mut client, CapacityCommand::Status)
            .await
            .current
            .unwrap()
            .context_tokens,
        262_144
    );

    engine(&mut client, EngineCommand::Start).await.unwrap();
    assert_eq!(
        staged(&harness.newest_generation()).1,
        [FULL_CONTEXT_TOKENS].into()
    );
    let applied = read_applied(&harness.paths.state).unwrap().unwrap();
    assert_eq!(
        applied.receipt_digest,
        Some(harness.receipt().unwrap().digest())
    );
    harness.stop().await;
}

/// Answer every token count with `tokens` and refuse every chat request as
/// oMLX's memory guard does, counting the turn requests, which offer tools,
/// unlike a compaction summary.
fn refuse_as_the_guard(
    upstream: Upstream,
    tokens: u64,
) -> (Arc<std::sync::atomic::AtomicUsize>, JoinHandle<()>) {
    let chats = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = chats.clone();
    let task = tokio::spawn(async move {
        loop {
            let (stream, _) = upstream.0.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let path = line.split_whitespace().nth(1).unwrap().to_owned();
            let mut length = 0;
            loop {
                line.clear();
                stream.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            stream.read_exact(&mut body).await.unwrap();
            let mut stream = stream.into_inner();
            if path == "/v1/tokenize" {
                let ids = vec!["1"; tokens as usize].join(",");
                let count = format!(r#"{{"count":{tokens},"tokens":[{ids}]}}"#);
                reply(&mut stream, "application/json", &count).await;
                continue;
            }
            let request: Value = serde_json::from_slice(&body).unwrap();
            if request.get("tools").is_some() {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            let refusal = json!({
                "error": {
                    "message": "Prefill memory guard: estimated peak exceeds the limit.",
                    "type": "invalid_request_error",
                    "code": "prefill_memory_exceeded",
                    "omlx_code": "prefill_memory_exceeded",
                    "estimated_bytes": 120_000_000_000_u64,
                    "limit_bytes": 103_000_000_000_u64,
                },
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{refusal}",
                refusal.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    (chats, task)
}

/// Runtime health (design section 9.3, test 11): two guard refusals of
/// prompts below 90% of the measured ceiling hold the next requests to 90%
/// of the smallest refused prompt, with the notice, and the health record
/// keeps the sizes. A new receipt clears the cap, the notice and the
/// record.
#[tokio::test]
async fn two_guard_refusals_below_the_ceiling_cap_it_until_a_new_receipt() {
    use crate::capacity::health::read_health;
    let mut harness = Harness::new(Some(RESULT_262K));
    harness.initialize().await;
    harness.measure(1, 589_824);
    let measured = harness.receipt().unwrap();
    let upstream = Upstream::start(&harness).await;
    let mut client = harness.start().await;
    let status = capacity(&mut client, CapacityCommand::Status).await;
    assert_eq!(status.current.unwrap().context_tokens, 589_824);
    assert_eq!(status.health, None);
    assert_eq!(status.auto_probe, AutoProbe::Off);

    let (chats, server) = refuse_as_the_guard(upstream, 300_000);
    let turn = async |client: &mut Client| {
        let session = harness.session(client).await;
        let run = turn_run(
            ask(
                client,
                ClientAction::StartTurn(Box::new(begin_turn(&session))),
            )
            .await,
        );
        settled(client, run.id).await
    };
    // One refused turn is one error, which sets no cap.
    let run = turn(&mut client).await;
    assert_eq!(run.state, RunState::Blocked, "{run:?}");
    assert_eq!(chats.load(std::sync::atomic::Ordering::SeqCst), 1);
    let status = capacity(&mut client, CapacityCommand::Status).await;
    assert_eq!(status.health, None, "{status:?}");
    let run = turn(&mut client).await;
    assert_eq!(run.state, RunState::Blocked, "{run:?}");
    let refused = chats.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(refused, 2);
    // The next turn is held to 270,000 tokens, which its 300,000-token
    // prompt exceeds, so its request never reaches the model.
    let held = turn(&mut client).await;
    assert_eq!(held.state, RunState::Blocked);
    assert_eq!(chats.load(std::sync::atomic::Ordering::SeqCst), refused);
    server.abort();

    let status = capacity(&mut client, CapacityCommand::Status).await;
    let health = status.health.expect("the capacity errors' notice");
    assert_eq!(health.cap_tokens, Some(270_000));
    let notice = health.cap_notice.unwrap();
    assert!(
        notice
            == "Capacity errors at 300,000 tokens (2 in 24 h); the measured ceiling may be too \
                high for current memory use. Choose a lower ceiling in /model.",
        "{notice}"
    );
    let record = read_health(&harness.paths.state, "omlx", &harness.profile.model)
        .unwrap()
        .unwrap();
    assert_eq!(record.receipt_digest, Some(measured.digest()));
    assert_eq!(record.errors.len(), 2, "{record:?}");
    assert!(
        record
            .errors
            .iter()
            .all(|error| error.prompt_tokens == 300_000 && error.ceiling_tokens == 589_824),
        "{record:?}"
    );

    // A new measurement clears the cap and starts the record again.
    harness.script.release();
    capacity(&mut client, start(CapacityStart::Idle)).await;
    assert_eq!(finished(&mut client).await.phase, CapacityPhase::Applied);
    let status = capacity(&mut client, CapacityCommand::Status).await;
    assert_eq!(status.current.unwrap().context_tokens, 262_144);
    assert_eq!(status.health, None);
    let record = read_health(&harness.paths.state, "omlx", &harness.profile.model)
        .unwrap()
        .unwrap();
    assert_eq!(
        record.receipt_digest,
        Some(harness.receipt().unwrap().digest())
    );
    assert!(record.errors.is_empty());
    harness.stop().await;
}

/// A probe-run record that a probe was deferred `ago_ms` before now.
fn deferred_run(harness: &Harness, ago_ms: u64) {
    let now = crate::now_ms();
    crate::capacity::write_probe_run(
        &harness.paths.state,
        &crate::capacity::ProbeRun {
            schema_version: crate::capacity::CAPACITY_RECORD_SCHEMA_VERSION,
            run_id: "deferred-run".into(),
            phase: crate::capacity::ProbePhase::Deferred,
            backend: harness.profile.backend.clone(),
            model: harness.profile.model.clone(),
            started_at_ms: now - ago_ms - 1_000,
            updated_at_ms: now - ago_ms,
            engine: None,
            previous_receipt: None,
            candidate: None,
            detail: Some("deferred: the GPU was busy".into()),
            measurements: None,
        },
    )
    .unwrap();
}

/// No probe starts while `window` passes and more: the last run and the
/// automatic probe record stay as they were, and the host unmeasured.
async fn no_probe_starts(harness: &mut Harness, window: Duration) {
    let state = harness.paths.state.clone();
    let automatic = || {
        crate::capacity::auto_probe::read_auto_probe(&state)
            .unwrap()
            .map(|record| record.run_id)
    };
    let before = (automatic(), read_probe_run(&state).unwrap());
    let mut client = harness.start().await;
    tokio::time::sleep(window * 3).await;
    let status = capacity(&mut client, CapacityCommand::Status).await;
    assert!(
        status
            .run
            .as_ref()
            .is_none_or(|run| run.phase.is_finished()),
        "{status:?}"
    );
    assert_eq!((automatic(), read_probe_run(&state).unwrap()), before);
    assert!(harness.receipt().is_none());
    harness.stop().await;
}

/// Under `auto_probe = "idle"` the daemon probes an unmeasured host by
/// itself once nothing has run for the idle window, and says the run was
/// automatic. `prompt` never starts one, and neither does `idle` while the
/// engine is inhibited, within a day of a deferred probe, or within a day
/// of its last automatic probe.
#[tokio::test]
async fn an_idle_daemon_probes_an_unmeasured_host_once_its_window_passes() {
    let window = Duration::from_millis(300);
    let mut harness = Harness::new(Some(ScriptedResult {
        context_tokens: 524_288,
        instances: 1,
    }));
    harness.script.release();
    harness.auto_probe_idle = Some(window);
    harness.initialize().await;

    // With no opt-in the daemon neither asks nor starts a probe.
    no_probe_starts(&mut harness, window).await;
    let mut client = harness.start().await;
    assert_eq!(
        capacity(&mut client, CapacityCommand::Status)
            .await
            .auto_probe,
        AutoProbe::Off
    );
    harness.stop().await;

    harness.auto_probe = AutoProbe::Prompt;
    no_probe_starts(&mut harness, window).await;
    harness.auto_probe = AutoProbe::Idle;
    // A probe deferred within the last day holds it.
    deferred_run(&harness, 23 * 60 * 60 * 1000);
    no_probe_starts(&mut harness, window).await;
    // So does an engine `quip engine stop` released.
    deferred_run(&harness, 25 * 60 * 60 * 1000);
    harness.inhibit();
    no_probe_starts(&mut harness, window).await;
    fs::remove_file(harness.paths.state.join(INTENT_FILE)).unwrap();

    // Idle for the window, the daemon probes and applies the receipt.
    let window = Duration::from_millis(1_500);
    harness.auto_probe_idle = Some(window);
    let started = std::time::Instant::now();
    let mut client = harness.start().await;
    let status = capacity(&mut client, CapacityCommand::Status).await;
    assert_eq!(status.auto_probe, AutoProbe::Idle);
    assert_eq!(status.run.unwrap().run_id, "deferred-run");
    let run = run_until(&mut client, |run| run.automatic && run.phase.is_finished()).await;
    assert!(started.elapsed() >= window, "{:?}", started.elapsed());
    assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
    // The limits before it tell clients this daemon ran it.
    assert!(run.before.is_some(), "{run:?}");
    // Its measurement knows it is automatic, so a cold page cache defers it.
    assert_eq!(
        harness.script.trigger(),
        Some(crate::capacity::probe::ProbeTrigger::Automatic)
    );
    assert_eq!(run.after.as_ref().unwrap().context_tokens, 524_288);
    assert_eq!(harness.receipt().unwrap().context_tokens, 524_288);
    let record = crate::capacity::auto_probe::read_auto_probe(&harness.paths.state)
        .unwrap()
        .unwrap();
    assert_eq!(record.run_id, run.run_id);
    harness.stop().await;
    // The next daemon reads the run back from its record, still automatic
    // but with nothing from before it.
    let mut client = harness.start().await;
    let recorded = capacity(&mut client, CapacityCommand::Status)
        .await
        .run
        .unwrap();
    assert_eq!(recorded.run_id, run.run_id);
    assert!(
        recorded.automatic && recorded.before.is_none(),
        "{recorded:?}"
    );
    harness.stop().await;

    // Within a day of that attempt, a host that is unmeasured again waits.
    fs::remove_file(crate::capacity::receipt_path(
        &harness.paths.state,
        &harness.profile,
    ))
    .unwrap();
    harness.auto_probe_idle = Some(Duration::from_millis(300));
    no_probe_starts(&mut harness, Duration::from_millis(300)).await;
}

/// The M5 Max with a raised GPU wired-memory limit.
fn m5_max_rewired() -> HostFacts {
    let mut facts = m5_max();
    if let PlatformFacts::Mac(mac) = &mut facts.platform {
        mac.wired_limit_mb = Some(245_760);
    }
    facts
}

/// What doctor computes for the receipt the daemon reads now: the lookup's
/// state and the changed fields, with the measurement's report and the
/// facts of the host the harness runs.
fn stale_fields(harness: &Harness) -> Vec<crate::capacity::StaleField> {
    let plan = Harness::plan_in(
        &harness.paths,
        &harness.python,
        harness.instances,
        harness.offload,
    )
    .with_host(Arc::new(harness.host));
    let (target, facts) = plan.probe_target().unwrap();
    let crate::capacity::ReceiptLookup::Stale { receipt, .. } = target.lookup(&harness.paths.state)
    else {
        panic!("a stale receipt");
    };
    let report = crate::capacity::read_report(
        &harness.paths.state,
        &target.profile.backend,
        &target.profile.model,
    )
    .unwrap();
    crate::capacity::staleness_with_facts(
        &receipt,
        report.as_ref(),
        &target,
        &facts.fingerprint_facts(),
    )
    .into_iter()
    .map(|change| change.field)
    .collect()
}

/// After a measurement, a changed host fact, instance count or backend
/// revision each makes the daemon fall back to the conservative ceiling
/// at its next start, with the changed field named; under `auto_probe =
/// "idle"` the daemon then measures again once its idle window passes.
#[tokio::test]
async fn a_changed_host_count_or_backend_falls_back_until_an_idle_daemon_measures_again() {
    use crate::capacity::{ProfileField, StaleField};
    let mut harness = Harness::new(Some(ScriptedResult {
        context_tokens: 524_288,
        instances: 1,
    }));
    harness.script.release();
    let mut client = harness.start().await;
    let session = harness.session(&mut client).await;
    capacity(&mut client, start(CapacityStart::Idle)).await;
    assert_eq!(finished(&mut client).await.phase, CapacityPhase::Applied);
    assert_eq!(chat_window(&mut client, &session).await, 524_288);
    harness.stop().await;

    let falls_back = async |harness: &mut Harness| {
        let mut client = harness.start().await;
        assert_eq!(chat_window(&mut client, &session).await, FALLBACK);
        let current = capacity(&mut client, CapacityCommand::Status)
            .await
            .current
            .unwrap();
        assert!(
            current.automatic && current.measured_at.is_none(),
            "{current:?}"
        );
        harness.stop().await;
    };

    // The host: the report names the fact.
    harness.host = m5_max_rewired;
    falls_back(&mut harness).await;
    assert_eq!(
        stale_fields(&harness),
        [StaleField::HostFact("iogpu.wired_limit_mb".into())]
    );
    harness.host = m5_max;

    // The instance count, pinned to another than the measured one.
    harness.instances = std::num::NonZeroU32::new(2);
    falls_back(&mut harness).await;
    assert_eq!(
        stale_fields(&harness),
        [StaleField::Profile(ProfileField::Instances)]
    );
    harness.instances = None;

    // The backend, as after an update: the receipt names another revision.
    let mut receipt = harness.receipt().unwrap();
    receipt.profile.backend_revision = "0.8.4 0123456789abcdef preset:76543210".into();
    let path = crate::capacity::receipt_path(&harness.paths.state, &harness.profile);
    fs::remove_file(&path).unwrap();
    write_receipt(
        &harness.paths.state,
        &CapacityReceipt::new(
            receipt.profile.clone(),
            receipt.context_tokens,
            receipt.measured_at_ms,
            &receipt.method,
        ),
    )
    .unwrap();
    falls_back(&mut harness).await;
    assert_eq!(
        stale_fields(&harness),
        [StaleField::Profile(ProfileField::BackendRevision)]
    );

    // Idle for its window, the daemon measures the host again.
    harness.auto_probe = AutoProbe::Idle;
    harness.auto_probe_idle = Some(Duration::from_millis(500));
    harness.script.set_result(Some(ScriptedResult {
        context_tokens: 458_752,
        instances: 1,
    }));
    let mut client = harness.start().await;
    assert_eq!(chat_window(&mut client, &session).await, FALLBACK);
    let run = run_until(&mut client, |run| run.automatic && run.phase.is_finished()).await;
    assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
    assert_eq!(chat_window(&mut client, &session).await, 458_752);
    assert_eq!(harness.receipt().unwrap().context_tokens, 458_752);
    harness.stop().await;
}

async fn chat_model_catalog(client: &mut Client) -> ChatModelCatalog {
    let Ok(ServerResult::ChatModelCatalog(catalog)) =
        ask(client, ClientAction::ListChatModels).await
    else {
        panic!("expected the chat model catalog");
    };
    catalog
}

/// A model `quip model download` installs in a terminal while the engine
/// runs, outside the daemon, is listed from a later listing of the chat
/// models, with the default unchanged (design section 7.3), so a chat can
/// pick it in `/model`.
#[tokio::test]
async fn a_model_installed_in_a_terminal_is_listed_from_a_later_listing() {
    let mut harness = Harness::new(None);
    let mut client = harness.start().await;
    let session = harness.session(&mut client).await;
    Harness::plan_in(&harness.paths, &harness.python, None, false).install("qwen4-standard");
    let catalog = bounded(async {
        loop {
            let catalog = chat_model_catalog(&mut client).await;
            if catalog.models.len() == 2 {
                return catalog;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert_eq!(catalog.models[1].id, "qwen4-standard");
    assert_eq!(catalog.default_model.as_deref(), Some("qwen4-abliterated"));
    let Ok(ServerResult::ChatModels(state)) = ask(
        &mut client,
        ClientAction::GetChatModels {
            session_id: session.id,
        },
    )
    .await
    else {
        panic!("expected the chat's models");
    };
    assert!(
        state
            .models
            .iter()
            .any(|model| model.id == "qwen4-standard")
    );
    harness.stop().await;
}

/// With a turn in flight on the loaded model, a model installed in a
/// terminal, and another chat's turn waiting for it, the inventory swap
/// starts once that turn has waited the harness's `swap_wait`, and waits
/// for the turn in flight for [`SWITCH_MAX_WAIT`]. Returns, once the swap
/// holds the engine, the model server's side of the request in flight and
/// both turns' runs.
async fn draining_swap(
    harness: &mut Harness,
    client: &mut Client,
    upstream: &Upstream,
) -> (TcpStream, Run, Run) {
    let session = harness.session(client).await;
    let other = harness.session(client).await;
    let running = turn_run(
        ask(
            client,
            ClientAction::StartTurn(Box::new(begin_turn(&session))),
        )
        .await,
    );
    let (stream, _) = upstream.chat().await;
    Harness::plan_in(&harness.paths, &harness.python, None, false).install("qwen4-standard");
    bounded(async {
        while chat_model_catalog(client).await.models.len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let Ok(ServerResult::ChatModels(state)) = ask(
        client,
        ClientAction::GetChatModels {
            session_id: other.id,
        },
    )
    .await
    else {
        panic!("expected the chat's models");
    };
    let picked = ask(
        client,
        ClientAction::SetChatModels(ChatModelUpdate {
            session_id: other.id,
            expected_revision: state.preferences.revision,
            change: ChatModelChange::Model("qwen4-standard".into()),
        }),
    )
    .await;
    assert!(picked.is_ok(), "{picked:?}");
    let waiting = turn_run(
        ask(
            client,
            ClientAction::StartTurn(Box::new(begin_turn(&other))),
        )
        .await,
    );
    // That turn says it waits for its model to load (design section 7.3).
    bounded(async {
        loop {
            let Ok(ServerResult::TurnPreview(preview)) = ask(
                client,
                ClientAction::GetTurnPreview {
                    run_id: waiting.id,
                    after: None,
                },
            )
            .await
            else {
                panic!("expected a turn preview");
            };
            if preview.is_some_and(|preview| {
                preview.phase == TurnPhase::WaitingForModel && preview.wait == Some(TurnWait::Model)
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    // The swap runs as the engine's transition, which answers busy.
    bounded(async {
        while engine(client, EngineCommand::Status).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    (stream, running, waiting)
}

/// `quip engine stop` while an inventory swap waits for a turn in flight
/// ends the swap at once, not at its bound, and then runs: the engine
/// stops, inhibited, and no generation launches (design section 7.9).
#[tokio::test]
async fn an_engine_stop_ends_a_swap_that_waits_for_a_turn_in_flight() {
    let mut harness = Harness::new(None);
    harness.swap_wait = Some(Duration::from_secs(3));
    let upstream = Upstream::start(&harness).await;
    let mut client = harness.start().await;
    let launched = harness.generations();
    let (_stream, running, waiting) = draining_swap(&mut harness, &mut client, &upstream).await;
    let started = std::time::Instant::now();
    let stopped = engine(&mut client, EngineCommand::Stop { force: true })
        .await
        .unwrap();
    // The swap would wait two minutes for the turn in flight before the
    // stop ran.
    assert!(
        started.elapsed() < SWITCH_MAX_WAIT / 2,
        "{:?}",
        started.elapsed()
    );
    assert!(stopped.inhibited);
    assert_eq!(stopped.process_id, None);
    assert_eq!(harness.generations(), launched);
    for run in [running, waiting] {
        assert_eq!(settled(&mut client, run.id).await.state, RunState::Blocked);
    }
    harness.stop().await;
}

/// A daemon stop while an inventory swap waits for a turn in flight ends
/// the swap before the daemon cancels that turn, so the engine stops
/// without launching a generation first.
#[tokio::test]
async fn a_daemon_stop_ends_a_swap_without_launching_a_generation() {
    let mut harness = Harness::new(None);
    harness.swap_wait = Some(Duration::from_secs(3));
    let upstream = Upstream::start(&harness).await;
    let mut client = harness.start().await;
    let launched = harness.generations();
    let (_stream, _, _) = draining_swap(&mut harness, &mut client, &upstream).await;
    drop(client);
    harness.stop().await;
    assert_eq!(harness.generations(), launched);
}

/// `quip restart` while an inventory swap waits for a turn in flight: the
/// forced lifecycle stop ends the swap at once, so the stop is prepared
/// instead of refused as busy, and the daemon exits without launching a
/// generation.
#[tokio::test]
async fn a_lifecycle_stop_ends_a_swap_without_launching_a_generation() {
    let mut harness = Harness::new(None);
    harness.swap_wait = Some(Duration::from_secs(3));
    let upstream = Upstream::start(&harness).await;
    let mut client = harness.start().await;
    let launched = harness.generations();
    let (_stream, _, _) = draining_swap(&mut harness, &mut client, &upstream).await;
    // An ordinary update leaves the swap running. Force still owns the stop.
    bounded(super::script::refuse_update_during_transition(
        &harness.paths,
        &mut client,
    ))
    .await;
    assert!(engine(&mut client, EngineCommand::Status).await.is_err());
    let status = crate::lifecycle::lifecycle_status(&mut client)
        .await
        .unwrap();
    let ticket = ShutdownTicket::new(&status, true);
    let started = std::time::Instant::now();
    // The swap would wait two minutes for the turn in flight, longer than
    // the daemon waits for it to end before it refuses the stop as busy.
    let mut status = crate::lifecycle::prepare_shutdown(&mut client, &ticket)
        .await
        .unwrap();
    // The forced stop cancels the turns, as a service manager's client
    // waits for.
    while status.operation.as_ref().unwrap().phase == ShutdownPhase::Draining {
        tokio::time::sleep(Duration::from_millis(20)).await;
        status = crate::lifecycle::lifecycle_status(&mut client)
            .await
            .unwrap();
    }
    assert!(
        started.elapsed() < SWITCH_MAX_WAIT / 2,
        "{:?}",
        started.elapsed()
    );
    assert_eq!(status.operation.unwrap().phase, ShutdownPhase::Prepared);
    crate::lifecycle::commit_shutdown(&mut client, &ticket)
        .await
        .unwrap();
    let daemon = harness.daemon.take().unwrap();
    bounded(daemon.task).await.unwrap().unwrap();
    assert_eq!(harness.generations(), launched);
}

/// A default model saved while the engine runs, installed after it
/// launched, becomes the default without a daemon or engine restart
/// command (design sections 7.3 and 7.5): the daemon reads the saved
/// default at once, reads the installed models again since it does not list
/// it, and with no model loaded swaps to a generation that serves both.
#[tokio::test]
async fn a_saved_default_installed_while_the_engine_runs_joins_it_without_a_restart() {
    let mut harness = Harness::new(None);
    harness.initialize().await;
    // The configured model's own ceiling, below the other's.
    harness.measure(1, 131_072);
    let store = SettingsStore::open(&harness.paths.config).unwrap();
    let python = harness.python.join("python");
    let omlx = |model: &str| Settings {
        execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings {
            model: model.into(),
            ..ManagedOmlxSettings::new(python.clone())
        }),
        ..Settings::default()
    };
    let first = store.initialize(omlx("qwen4-abliterated")).unwrap();
    harness.live_settings = true;
    let mut client = harness.start().await;
    let catalog = chat_model_catalog(&mut client).await;
    let ids = |catalog: &ChatModelCatalog| {
        catalog
            .models
            .iter()
            .map(|model| model.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&catalog), ["qwen4-abliterated"]);
    assert_eq!(catalog.default_model.as_deref(), Some("qwen4-abliterated"));
    let launched = harness.newest_generation();
    assert_eq!(staged(&launched).0, 1);

    // `quip model download` in a terminal installs a second model, and the
    // default changes to it.
    Harness::plan_in(&harness.paths, &harness.python, None, false).install("qwen4-standard");
    store.update(&first.stamp, omlx("qwen4-standard")).unwrap();
    let catalog = bounded(async {
        loop {
            let catalog = chat_model_catalog(&mut client).await;
            if catalog.default_model.as_deref() == Some("qwen4-standard") {
                return catalog;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert_eq!(ids(&catalog), ["qwen4-abliterated", "qwen4-standard"]);
    let status = bounded(async {
        loop {
            // The status is busy while the swap runs.
            if harness.newest_generation() != launched
                && let Ok(status) = engine(&mut client, EngineCommand::Status).await
                && status.process_id.is_some()
            {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(!status.inhibited);
    assert_eq!(staged(&harness.newest_generation()).0, 2);
    // The hot default has moved on but the engine still measures its
    // original model. Neither a stale picker nor the new default may
    // interrupt work on the strength of just one of the two IDs.
    let capacity_status = capacity(&mut client, CapacityCommand::Status).await;
    assert_eq!(
        capacity_status.probe_model.as_deref(),
        Some("qwen4-abliterated")
    );
    for model in ["qwen4-abliterated", "qwen4-standard"] {
        let command = CapacityCommand::ProbeModel {
            model: model.into(),
            request: CapacityProbeRequest::default(),
        };
        let error = ask(&mut client, ClientAction::Capacity(Box::new(command)))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
    }
    assert_eq!(
        engine(&mut client, EngineCommand::Status)
            .await
            .unwrap()
            .process_id,
        status.process_id
    );
    // A new terminal's footer names the new default, as a chat on it does,
    // at that model's ceiling.
    let catalog = chat_model_catalog(&mut client).await;
    let row = catalog
        .models
        .iter()
        .find(|model| model.id == "qwen4-standard")
        .unwrap();
    let Ok(ServerResult::DisplayProfile(Some(profile))) =
        ask(&mut client, ClientAction::GetDisplayProfile).await
    else {
        panic!("expected the display profile");
    };
    let automatic = row.context.as_ref().unwrap().default;
    assert_eq!(
        (profile.model.as_str(), profile.context_tokens),
        ("qwen4-standard", automatic)
    );
    assert!(automatic > 131_072);
    assert_eq!(row.context_tokens, FULL_CONTEXT_TOKENS);
    let policy = profile.context_policy.unwrap();
    assert!(policy.trigger_tokens > 131_072, "{policy:?}");
    // The daemon applied the change without a restart.
    let Ok(ServerResult::Lifecycle(lifecycle)) = ask(
        &mut client,
        ClientAction::Lifecycle(LifecycleCommand::Inspect),
    )
    .await
    else {
        panic!("expected the lifecycle status");
    };
    assert!(lifecycle.settings.unwrap().restart_pending.is_empty());

    // Retiring the original default leaves the same backend generation
    // serving the new one. Both the plan and a new run must use its limits.
    let removed = ask(
        &mut client,
        ClientAction::Models(Box::new(ModelCommand::Remove {
            model: "qwen4-abliterated".into(),
            keep_files: true,
        })),
    )
    .await
    .unwrap();
    assert!(
        matches!(removed, ServerResult::Models(reply) if matches!(*reply, ModelReply::Removed { .. }))
    );
    let now = capacity(&mut client, CapacityCommand::Status).await;
    assert_eq!(now.probe_model.as_deref(), Some("qwen4-standard"));
    assert_eq!(now.current.unwrap().context_tokens, automatic);
    let started = capacity(
        &mut client,
        CapacityCommand::ProbeModel {
            model: "qwen4-standard".into(),
            request: CapacityProbeRequest::default(),
        },
    )
    .await;
    let running = started.run.unwrap();
    assert_eq!(running.before.unwrap().context_tokens, automatic);
    capacity(
        &mut client,
        CapacityCommand::CancelRun {
            model: "qwen4-standard".into(),
            run_id: running.run_id,
        },
    )
    .await;
    assert_eq!(finished(&mut client).await.phase, CapacityPhase::Cancelled);
    harness.stop().await;
}

mod plan_changes;
