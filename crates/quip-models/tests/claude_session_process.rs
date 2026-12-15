//! The claude-session transport's process layer against `quip-fake-claude`
//! (CT §5, §8.3, §14, §19.1; milestone T1, first half).
//!
//! Each test lays out its own state, a temporary `HOME` and config dirs,
//! and a `PATH` whose `claude` is a symlink to the fake, which speaks only
//! to `FakeAnthropic` on loopback. No real `claude`, config dir or
//! credential is touched; the one real-binary test is ignored, and runs
//! with `--ignored` and `QUIP_TEST_CLAUDE_BIN` set, which it requires,
//! against the fake server with a dummy key.

mod support;

use quip_external_config::{EnvView, claude::transport::SettingSources, scrub::Scrubber};
use quip_external_session::claude::write::{
    AssistantBlock, Entry, Entrypoint, LineIds, RenderedSession, SessionHeader, SingleText,
    StopReason, UserBlock, render,
};
use quip_models::wire::{
    anthropic::model::ThinkingDisplay,
    claude_session::{
        Audit, CALIBRATION_API_KEY, ClaudeSessionHost, Controls, KillReason, Launch, LaunchError,
        Limits, PID_FILE, Profile, StepArgs, StepError, StepProcess, SweepReport, args,
        control_variables, find_claude, has_leftovers, is_removed,
        protocol::{self, McpReply, McpServer},
    },
};
use serde_json::{Value, json};
use std::{
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use support::{
    fake_providers::{Body, FakeAnthropic, Scripted, SseFrame, anthropic},
    sentinel::Sentinel,
};
use uuid::Uuid;

const MODEL: &str = "claude-opus-5-5";
const SYSTEM: &str = "You are Quip, a coding agent.";

/// One test's layout: Quip's state, a `bin/claude` symlink to the fake, a
/// `HOME`, the fake's record and `FakeAnthropic`, and a scratch root of its
/// own, short and in `/tmp`, for the steps' `CLAUDE_CODE_TMPDIR`.
struct Rig {
    dir: tempfile::TempDir,
    scratch: tempfile::TempDir,
    host: ClaudeSessionHost,
    fake: FakeAnthropic,
    key: Sentinel,
}

impl Rig {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["bin", "home", "user-config", "state", "shared-socks", "xdg"] {
            std::fs::create_dir(dir.path().join(sub)).unwrap();
        }
        let scratch = tempfile::Builder::new()
            .prefix("qcs")
            .tempdir_in("/tmp")
            .unwrap();
        std::os::unix::fs::symlink(
            env!("CARGO_BIN_EXE_quip-fake-claude"),
            dir.path().join("bin/claude"),
        )
        .unwrap();
        let (host, report) = ClaudeSessionHost::open_with_scratch(
            dir.path().join("state/claude-session"),
            std::fs::canonicalize(scratch.path()).unwrap().join("root"),
        )
        .unwrap();
        assert_eq!(report, SweepReport::default());
        Self {
            dir,
            scratch,
            host,
            fake: FakeAnthropic::start().await,
            key: Sentinel::new(),
        }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("state/claude-session")
    }

    fn scratch_root(&self) -> PathBuf {
        std::fs::canonicalize(self.scratch.path())
            .unwrap()
            .join("root")
    }

    /// Where the fake binds its socket when `CLAUDE_CODE_TMPDIR` is too long
    /// for it, as Claude Code binds it in `/tmp/cc-socks-<uid>`.
    fn shared_socks(&self) -> PathBuf {
        self.dir.path().join("shared-socks")
    }

    /// The snapshot's `XDG_RUNTIME_DIR`, as a Linux session has one, where
    /// the fake binds its socket unless the step points it elsewhere.
    fn session_runtime(&self) -> PathBuf {
        self.dir.path().join("xdg")
    }

    /// Opens another host on this rig's state and scratch, as a daemon
    /// starting would.
    fn reopen(&self) -> (ClaudeSessionHost, SweepReport) {
        ClaudeSessionHost::open_with_scratch(self.root(), self.scratch_root()).unwrap()
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("fake-claude.jsonl")
    }

    /// A chat snapshot taken inside a Claude Code session: the fake's
    /// variables, a sentinel key and the session's own variables, which the
    /// fake refuses to see.
    fn snapshot(&self, scenario: &str) -> EnvView {
        EnvView::from_vars([
            (
                "PATH",
                format!("{}:/usr/bin:/bin", self.dir.path().join("bin").display()),
            ),
            ("HOME", self.dir.path().join("home").display().to_string()),
            ("SHELL", "/bin/sh".into()),
            ("LANG", "C".into()),
            ("ANTHROPIC_BASE_URL", self.fake.base_url()),
            ("ANTHROPIC_API_KEY", self.key.as_str().to_owned()),
            ("FAKE_CLAUDE_SCENARIO", scenario.into()),
            ("FAKE_CLAUDE_LOG", self.log().display().to_string()),
            (
                "FAKE_CLAUDE_SHARED_SOCKS",
                self.shared_socks().display().to_string(),
            ),
            (
                "XDG_RUNTIME_DIR",
                self.session_runtime().display().to_string(),
            ),
            ("CLAUDECODE", "1".into()),
            ("CLAUDE_CODE_ENTRYPOINT", "cli".into()),
            ("CLAUDE_CODE_SESSION_ID", "outer".into()),
            ("CLAUDE_CODE_CHILD_SESSION", "1".into()),
            ("CLAUDE_EFFORT", "max".into()),
            ("CLAUDE_CODE_SIMPLE", "1".into()),
            ("CLAUDE_CODE_RETRY_WATCHDOG", "1".into()),
        ])
    }

    fn program(&self) -> PathBuf {
        let program = find_claude(&self.snapshot("text")).expect("the fake is on PATH");
        assert_eq!(
            program,
            std::fs::canonicalize(env!("CARGO_BIN_EXE_quip-fake-claude")).unwrap(),
            "the realpath, not the symlink"
        );
        program
    }

    fn session(&self) -> RenderedSession {
        session(&self.host)
    }

    async fn launch_with(
        &self,
        snapshot: &EnvView,
        profile: Profile,
        session: &RenderedSession,
        limits: Limits,
    ) -> StepProcess {
        let program = self.program();
        let controls = controls();
        self.host
            .launch(
                Launch {
                    program: &program,
                    session,
                    resume_at_final: false,
                    system_prompt: SYSTEM,
                    model: MODEL,
                    controls: &controls,
                    profile,
                    setting_sources: SettingSources::None,
                    audit: Audit::Records,
                    cleanup_period_days: Some(30),
                    enabled_plugins: &[],
                    snapshot,
                },
                limits,
            )
            .await
            .unwrap()
    }

    async fn launch(&self, scenario: &str, limits: Limits) -> StepProcess {
        let session = self.session();
        self.launch_with(
            &self.snapshot(scenario),
            Profile::UserConfig,
            &session,
            limits,
        )
        .await
    }

    /// The fake's records at `path`.
    fn records_at(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn records(&self) -> Vec<Value> {
        Self::records_at(&self.log())
    }

    /// The instance directory and its scratch hold nothing, and no socket
    /// went to the shared directory.
    async fn no_steps_left(&self) {
        let empty = |dir: &Path| {
            std::fs::read_dir(dir)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(true)
        };
        until("the step directory is removed", || {
            empty(self.host.instance_dir()) && empty(self.host.instance_scratch())
        })
        .await;
        assert!(
            empty(&self.shared_socks()),
            "a socket in the shared directory"
        );
        assert!(
            empty(&self.session_runtime()),
            "a socket in the session's runtime directory"
        );
    }
}

fn controls() -> Controls {
    Controls {
        effort: Some("low".into()),
        max_output_tokens: 4096,
        ..Controls::default()
    }
}

/// A two-round history whose last entry is the message the step sends.
fn session(host: &ClaudeSessionHost) -> RenderedSession {
    let header = SessionHeader {
        session_id: Uuid::new_v4(),
        cwd: host.neutral_cwd().display().to_string(),
        version: Some("2.1.340".into()),
        git_branch: Some(String::new()),
        entrypoint: Entrypoint::SdkCli,
        single_text: SingleText::Block,
        title: None,
        started_at_ms: 1_765_000_000_000,
        ids: LineIds::Random,
    };
    render(
        &header,
        &[
            Entry::User(vec![UserBlock::Text("What time is it?".into())]),
            Entry::Assistant {
                message_id: None,
                model: Some(MODEL.into()),
                content: vec![AssistantBlock::Text("Noon.".into())],
                stop_reason: StopReason::EndTurn,
                usage: None,
            },
            Entry::User(vec![UserBlock::Text("And in Tokyo?".into())]),
        ],
    )
    .unwrap()
}

/// Waits until `ready` holds, polling for up to 15 s.
async fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Whether `pid` runs: neither gone nor a zombie.
fn running(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let state = stat
            .rsplit_once(')')
            .and_then(|(_, tail)| tail.split_whitespace().next())
            .unwrap_or("X");
        !matches!(state, "Z" | "X")
    }
    #[cfg(target_os = "macos")]
    {
        match libproc::proc_pid::pidinfo::<libproc::bsd_info::BSDInfo>(pid as i32, 0) {
            Ok(info) => info.pbi_status != 5, // SZOMB
            Err(_) => false,
        }
    }
}

/// The live (not zombie) members of process group `group`.
fn members(group: u32) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .filter(|&pid| {
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                    return false;
                };
                let Some((_, tail)) = stat.rsplit_once(')') else {
                    return false;
                };
                let fields: Vec<&str> = tail.split_whitespace().collect();
                fields.len() > 2
                    && fields[2] == group.to_string()
                    && !matches!(fields[0], "Z" | "X")
            })
            .collect()
    }
    #[cfg(target_os = "macos")]
    {
        use libproc::processes::{ProcFilter, pids_by_type};
        pids_by_type(ProcFilter::ByProgramGroup { pgrpid: group })
            .unwrap_or_default()
            .into_iter()
            .filter(|&pid| pid != 0 && running(pid))
            .collect()
    }
}

/// Sends `initialize`, answers the MCP handshake for a server with no
/// tools, which begins before the answer to `initialize`, waits for that
/// answer and `system/init`, then sends the final user message.
async fn begin(process: &mut StepProcess) {
    let init = json!({"type": "control_request", "request_id": "quip-init",
        "request": {"subtype": "initialize", "sdkMcpServers": ["quip"]}});
    process.send(init.to_string().as_bytes()).await.unwrap();
    let server = McpServer::new(&[]);
    let mut answered = false;
    let init = loop {
        let frame = next(process).await.expect("system/init");
        if frame["type"] == "control_response" {
            assert_eq!(frame["response"]["request_id"], "quip-init");
            answered = true;
            continue;
        }
        if frame["type"] != "control_request" {
            break frame;
        }
        assert_eq!(frame["request"]["subtype"], "mcp_message");
        let McpReply::Answer(reply) = server.answer(&frame["request"]["message"]) else {
            panic!("the handshake calls no tool");
        };
        let request_id = frame["request_id"].as_str().unwrap();
        process
            .send(&protocol::mcp_response(request_id, &reply))
            .await
            .unwrap();
    };
    assert!(answered, "initialize was answered");
    assert_eq!(init["subtype"], "init");
    let user = json!({"type": "user", "uuid": Uuid::new_v4(), "parent_tool_use_id": null,
        "message": {"role": "user", "content": [{"type": "text", "text": "And in Tokyo?"}]}});
    process.send(user.to_string().as_bytes()).await.unwrap();
}

async fn next(process: &mut StepProcess) -> Option<Value> {
    process
        .next_line()
        .await
        .unwrap()
        .map(|line| serde_json::from_slice(&line).unwrap())
}

/// Reads frames until one matches.
async fn until_frame(process: &mut StepProcess, wanted: impl Fn(&Value) -> bool) -> Value {
    loop {
        let frame = next(process).await.expect("the frame before stdout ends");
        if wanted(&frame) {
            return frame;
        }
    }
}

fn is_delta(frame: &Value) -> bool {
    frame["type"] == "stream_event" && frame["event"]["type"] == "content_block_delta"
}

/// A text answer whose rest comes `delay` after its first delta.
fn slow_text(delay: Duration) -> Scripted {
    let frames = vec![
        SseFrame::event(
            "message_start",
            json!({"type": "message_start", "message": {"id": "msg_slow", "type": "message",
                "role": "assistant", "model": MODEL, "content": [], "stop_reason": null,
                "stop_sequence": null, "usage": {"input_tokens": 3, "output_tokens": 0}}}),
        ),
        SseFrame::event(
            "content_block_start",
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "text", "text": ""}}),
        ),
        SseFrame::event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": "Nine "}}),
        ),
        SseFrame::event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": "at night."}}),
        )
        .after(delay),
        SseFrame::event(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        SseFrame::event(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn",
                "stop_sequence": null}, "usage": {"output_tokens": 4}}),
        ),
        SseFrame::event("message_stop", json!({"type": "message_stop"})),
    ];
    Scripted::sse(frames)
}

fn held() -> Scripted {
    Scripted {
        status: 200,
        headers: Vec::new(),
        body: Body::Idle,
        delay: Duration::ZERO,
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().mode() & 0o777
}

/// A step runs the fixed command line in its own process group, in the
/// neutral working directory, with the snapshot's environment less the
/// enclosing session's variables; its files are owner-only while it runs,
/// the credential reaches the request only through the environment, and
/// the directory, and any child `claude` left, are gone once the step is.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_runs_the_designs_command_and_leaves_nothing() {
    let rig = Rig::new().await;
    rig.fake.push(anthropic::text(MODEL, "Nine at night."));
    let session = rig.session();
    let snapshot = rig.snapshot("text").with("FAKE_CLAUDE_GRANDCHILD", "1");
    let mut process = rig
        .launch_with(&snapshot, Profile::UserConfig, &session, Limits::default())
        .await;
    let step = process.step().to_owned();
    let cc_tmp = process.cc_tmp();
    // Once the final user message is sent, the client can append its audit
    // records before the test task gets another turn.
    let session_file = step.join("s").join(&session.file_name);
    assert_eq!(std::fs::read(&session_file).unwrap(), session.bytes);
    begin(&mut process).await;

    // While it runs: the layout, owner-only.
    assert_eq!(step.parent().unwrap(), rig.host.instance_dir());
    assert_eq!(cc_tmp.parent().unwrap(), rig.host.instance_scratch());
    for (path, expected) in [
        (step.clone(), 0o700),
        (step.join("s"), 0o700),
        (cc_tmp.clone(), 0o700),
        (session_file.clone(), 0o600),
        (step.join("system.txt"), 0o600),
        (step.join("overlay.json"), 0o600),
        (step.join(PID_FILE), 0o600),
    ] {
        assert_eq!(mode(&path), expected, "{}", path.display());
    }
    assert_eq!(
        std::fs::read_to_string(step.join("system.txt")).unwrap(),
        SYSTEM
    );
    let pid: Value = serde_json::from_slice(&std::fs::read(step.join(PID_FILE)).unwrap()).unwrap();
    assert_eq!(pid["pid"], process.pid());
    assert_eq!(pid["pgid"], process.pid());
    assert!(pid["start"].as_str().is_some_and(|start| !start.is_empty()));
    let overlay: Value =
        serde_json::from_slice(&std::fs::read(step.join("overlay.json")).unwrap()).unwrap();
    assert_eq!(overlay["cleanupPeriodDays"], 30);
    // The credential is in no step file.
    rig.key.assert_absent_in_dir(&step);
    // Claude Code's socket is in the step's scratch, not the shared
    // directory.
    let socket = cc_tmp.join(format!("cc-socks/{}.sock", process.pid()));
    assert!(
        std::fs::symlink_metadata(&socket)
            .unwrap()
            .file_type()
            .is_socket()
    );
    assert_eq!(std::fs::read_dir(rig.shared_socks()).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(rig.session_runtime()).unwrap().count(), 0);

    let result = until_frame(&mut process, |frame| frame["type"] == "result").await;
    assert_eq!(result["result"], "Nine at night.");
    process.close_stdin();
    assert_eq!(next(&mut process).await, None);
    let exit = process.finish().await;
    assert!(exit.status.unwrap().success());
    assert_eq!(exit.killed, None);
    // The fake CLI is a small shell script, whose peak resident size is a
    // few hundred KiB at most and about 200 KiB under dash on x86_64
    // Linux, so only a recorded, non-zero peak is required.
    let peak = exit.peak_rss.expect("the peak memory is recorded");
    assert!(peak > 0, "{peak} bytes");
    drop(exit);
    assert!(!step.exists());
    assert!(!cc_tmp.exists());
    rig.no_steps_left().await;
    // A child the step left behind went with its group.
    let grandchild = rig.records()[0]["grandchild"].as_u64().unwrap() as u32;
    until("the step's own child is gone", || !running(grandchild)).await;

    // The command line: exactly the design's, naming the step's files.
    let records = rig.records();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(Path::new(record["tmpdir"].as_str().unwrap()), cc_tmp);
    assert_eq!(Path::new(record["socket"].as_str().unwrap()), socket);
    let expected = args(&StepArgs {
        session_file: &session_file,
        resume_at: session.entry_uuids[1],
        overlay_file: &step.join("overlay.json"),
        system_file: &step.join("system.txt"),
        debug_file: &step.join("debug.log"),
        model: MODEL,
        thinking_display: ThinkingDisplay::Summarized,
        setting_sources: SettingSources::None,
        audit: Audit::Records,
    });
    let expected: Vec<String> = expected
        .iter()
        .map(|arg| arg.to_str().unwrap().to_owned())
        .collect();
    assert_eq!(record["args"], json!(expected));
    assert_eq!(
        Path::new(record["cwd"].as_str().unwrap()),
        rig.host.neutral_cwd()
    );
    assert_eq!(record["pgid"], record["pid"], "its own process group");
    assert_ne!(
        record["pgid"].as_u64().unwrap(),
        u64::from(
            rustix::process::getpgid(None)
                .unwrap()
                .as_raw_nonzero()
                .get()
                .unsigned_abs()
        )
    );
    // The environment: the snapshot without the session's variables, and
    // the control variables.
    let mut names: Vec<String> = snapshot
        .names()
        .filter(|name| !is_removed(name))
        .map(|name| name.to_str().unwrap().to_owned())
        .chain(
            control_variables(&controls(), &cc_tmp)
                .into_iter()
                .map(|(name, _)| name.to_owned()),
        )
        .collect();
    names.sort();
    names.dedup();
    assert_eq!(record["env"], json!(names));

    // The request carried the history, the system prompt and the
    // credential the environment held.
    let requests = rig.fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("x-api-key"), Some(rig.key.as_str()));
    let body = requests[0].json();
    // A history without context lines: Claude Code adds its own after the
    // final message, as the real one does; a calibrated step pins them
    // (claude_session_gate.rs).
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[3]["role"], "system");
    assert_eq!(body["system"][2]["text"], SYSTEM);
    assert_eq!(body["max_tokens"], 4096);
}

/// With `audit = "debug-log"`, Quip makes the step's `debug.log` empty and
/// owner-only before the start, the fake appends to it as Claude Code does,
/// and it goes with the step.
#[tokio::test(flavor = "multi_thread")]
async fn a_debug_log_step_gets_an_owner_only_log() {
    let rig = Rig::new().await;
    rig.fake.push(slow_text(Duration::from_millis(300)));
    let program = rig.program();
    let session = rig.session();
    let snapshot = rig.snapshot("text");
    let controls = controls();
    let mut process = rig
        .host
        .launch(
            Launch {
                program: &program,
                session: &session,
                resume_at_final: false,
                system_prompt: SYSTEM,
                model: MODEL,
                controls: &controls,
                profile: Profile::UserConfig,
                setting_sources: SettingSources::None,
                audit: Audit::DebugLog,
                cleanup_period_days: Some(30),
                enabled_plugins: &[],
                snapshot: &snapshot,
            },
            Limits::default(),
        )
        .await
        .unwrap();
    let debug_file = process.step().join("debug.log");
    begin(&mut process).await;
    assert_eq!(mode(&debug_file), 0o600);
    assert!(std::fs::read(&debug_file).is_ok_and(|log| !log.is_empty()));
    rig.key.assert_absent_in_dir(process.step());
    until_frame(&mut process, |frame| frame["type"] == "result").await;
    process.close_stdin();
    let exit = process.finish().await;
    assert!(exit.status.unwrap().success(), "{exit:?}");
    let args = rig.records()[0]["args"].clone();
    assert!(args.as_array().unwrap().ends_with(&[
        json!("--no-session-persistence"),
        json!("--debug-file"),
        json!(debug_file)
    ]));
    drop(exit);
    assert!(!debug_file.exists());
    rig.no_steps_left().await;
}

/// Each profile gives `claude` its own config dir and environment: the
/// user's config dir unchanged, Quip's isolated dir, or a calibration's
/// fresh one with only `PATH`, `SHELL` and `LANG` of the snapshot, a dummy
/// key and the loopback server. The fake writes its record into the config
/// dir it was given when no record path reaches it.
#[tokio::test(flavor = "multi_thread")]
async fn each_profile_gets_its_own_config_dir_and_environment() {
    let rig = Rig::new().await;
    let session = rig.session();
    let user_config = rig.dir.path().join("user-config");
    let snapshot = rig
        .snapshot("text")
        .without("FAKE_CLAUDE_LOG")
        .with("CLAUDE_CONFIG_DIR", &user_config);
    let calibration = rig.host.calibration_dirs().unwrap();
    let cases = [
        (Profile::UserConfig, user_config.clone()),
        (
            Profile::Isolated {
                config_dir: rig.host.isolated_config_dir().to_owned(),
            },
            rig.host.isolated_config_dir().to_owned(),
        ),
        (
            Profile::Calibration {
                home: calibration.home(),
                config_dir: calibration.config_dir(),
                base_url: rig.fake.base_url(),
            },
            calibration.config_dir(),
        ),
    ];
    for (profile, config_dir) in cases {
        rig.fake.push(anthropic::text(MODEL, "ok"));
        let mut process = rig
            .launch_with(&snapshot, profile.clone(), &session, Limits::default())
            .await;
        let cc_tmp = process.cc_tmp();
        begin(&mut process).await;
        until_frame(&mut process, |frame| frame["type"] == "result").await;
        process.close_stdin();
        let exit = process.finish().await;
        assert!(exit.status.unwrap().success(), "{profile:?}");

        let records = Rig::records_at(&config_dir.join("fake-claude.jsonl"));
        assert_eq!(
            records.len(),
            1,
            "{profile:?} used {}",
            config_dir.display()
        );
        let names: Vec<&str> = records[0]["env"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        let controls: Vec<&str> = control_variables(&controls(), &cc_tmp)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let mut expected: Vec<&str> = match &profile {
            Profile::Calibration { .. } => vec![
                "PATH",
                "SHELL",
                "LANG",
                "HOME",
                "CLAUDE_CONFIG_DIR",
                "ANTHROPIC_BASE_URL",
                "ANTHROPIC_API_KEY",
            ],
            _ => snapshot
                .names()
                .filter(|name| !is_removed(name))
                .map(|name| name.to_str().unwrap())
                .collect(),
        };
        expected.extend(controls);
        expected.sort();
        expected.dedup();
        assert_eq!(names, expected, "{profile:?}");
        let request = rig.fake.requests().pop().unwrap();
        let key = match &profile {
            Profile::Calibration { .. } => CALIBRATION_API_KEY,
            _ => rig.key.as_str(),
        };
        assert_eq!(request.header("x-api-key"), Some(key), "{profile:?}");
        std::fs::remove_file(config_dir.join("fake-claude.jsonl")).unwrap();
    }
    drop(calibration);
    rig.no_steps_left().await;
}

/// A session with no line before its final message can't be resumed, and
/// nothing is written for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_with_nothing_to_resume_at_is_refused_before_any_file() {
    let rig = Rig::new().await;
    let mut header_session = rig.session();
    header_session.entry_uuids.truncate(1);
    let program = rig.program();
    let controls = controls();
    let snapshot = rig.snapshot("text");
    let refused = rig
        .host
        .launch(
            Launch {
                program: &program,
                session: &header_session,
                resume_at_final: false,
                system_prompt: SYSTEM,
                model: MODEL,
                controls: &controls,
                profile: Profile::UserConfig,
                setting_sources: SettingSources::None,
                audit: Audit::Records,
                cleanup_period_days: None,
                enabled_plugins: &[],
                snapshot: &snapshot,
            },
            Limits::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(refused, LaunchError::NoResumePoint);
    assert!(
        std::fs::read_dir(rig.host.instance_dir())
            .unwrap()
            .next()
            .is_none()
    );
    assert!(rig.records().is_empty());
}

/// A `claude` that fails before it starts leaves its exit status and the
/// scrubbed start of its stderr, and the step directory goes all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_step_leaves_its_status_and_no_directory() {
    let rig = Rig::new().await;
    let mut process = rig.launch("crash_before_init", Limits::default()).await;
    let step = process.step().to_owned();
    let cc_tmp = process.cc_tmp();
    assert_eq!(next(&mut process).await, None);
    let exit = process.finish().await;
    assert_eq!(exit.status.unwrap().code(), Some(1));
    assert_eq!(exit.killed, None);
    let snapshot = rig.snapshot("x");
    assert_eq!(
        exit.stderr(&Scrubber::from_env(&snapshot)).trim(),
        "fake claude: crashed before init"
    );
    drop(exit);
    assert!(!step.exists());
    assert!(!cc_tmp.exists(), "with the socket the crash left");
    assert!(rig.fake.requests().is_empty());
    rig.no_steps_left().await;
}

/// A credential `claude` prints to stderr, whole or across the cut to 512
/// bytes, is scrubbed from what the step shows, and the exit's `Debug`
/// gives only stderr's size.
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_on_standard_error_never_shows() {
    let rig = Rig::new().await;
    let mut process = rig.launch("stderr_secret", Limits::default()).await;
    assert_eq!(next(&mut process).await, None);
    let exit = process.finish().await;
    assert_eq!(exit.status.unwrap().code(), Some(1));
    let snapshot = rig.snapshot("x");
    let shown = exit.stderr(&Scrubber::from_env(&snapshot));
    rig.key.assert_absent("the shown stderr", &shown);
    assert!(
        shown.starts_with("fake claude: auth failed for <redacted>\n"),
        "the scrubbed text is kept"
    );
    rig.key
        .assert_absent("the exit's Debug", format!("{exit:?}"));
}

/// A cancel kills the whole process group, a child `claude` started
/// included, at 0 ms, at 30 ms and mid-stream, and removes the step
/// directory; partial output read before it stays the caller's.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_at_any_moment_leaves_no_process_and_no_directory() {
    for moment in ["0 ms", "30 ms", "mid-stream"] {
        let rig = Rig::new().await;
        rig.fake.push(slow_text(Duration::from_secs(30)));
        let session = rig.session();
        let snapshot = rig.snapshot("text").with("FAKE_CLAUDE_GRANDCHILD", "1");
        let mut process = rig
            .launch_with(&snapshot, Profile::UserConfig, &session, Limits::default())
            .await;
        let pid = process.pid();
        let step = process.step().to_owned();
        let cc_tmp = process.cc_tmp();
        match moment {
            "0 ms" => {}
            "30 ms" => tokio::time::sleep(Duration::from_millis(30)).await,
            _ => {
                begin(&mut process).await;
                let delta = until_frame(&mut process, is_delta).await;
                assert_eq!(delta["event"]["delta"]["text"], "Nine ");
            }
        }
        drop(process);
        until(&format!("{moment}: the group is gone"), || {
            members(pid).is_empty()
        })
        .await;
        assert!(!running(pid), "{moment}");
        if let Some(grandchild) = rig
            .records()
            .first()
            .and_then(|record| record["grandchild"].as_u64())
        {
            until(&format!("{moment}: the grandchild is gone"), || {
                !running(grandchild as u32)
            })
            .await;
        }
        until(&format!("{moment}: the directory is gone"), || {
            !step.exists() && !cc_tmp.exists()
        })
        .await;
        rig.no_steps_left().await;
        assert!(rig.fake.requests().len() <= 1, "{moment}");
        if moment == "mid-stream" {
            let record = &rig.records()[0];
            assert!(record["grandchild"].is_u64());
            assert!(
                record["socket"]
                    .as_str()
                    .is_some_and(|socket| Path::new(socket).starts_with(&cc_tmp)),
                "the killed step's socket was in its scratch"
            );
        }
    }
}

/// The startup and idle watchdogs and the line cap kill the group, and so
/// does a `claude` that doesn't exit once its stdin closes; a flood of
/// stderr never blocks a step and is cut.
#[tokio::test(flavor = "multi_thread")]
async fn the_watchdogs_and_caps_kill_the_group() {
    let quick = Limits {
        startup: Duration::from_millis(300),
        ..Limits::default()
    };
    let rig = Rig::new().await;

    let mut process = rig.launch("slow_init", quick).await;
    let pid = process.pid();
    assert_eq!(
        process.next_line().await.unwrap_err(),
        StepError::StartupTimeout(Duration::from_millis(300))
    );
    assert_eq!(process.killed(), Some(KillReason::StartupTimeout));
    let exit = process.finish().await;
    assert_eq!(exit.killed, Some(KillReason::StartupTimeout));
    assert_eq!(exit.status.unwrap().code(), None, "killed by a signal");
    drop(exit);
    assert!(members(pid).is_empty());

    rig.fake.push(slow_text(Duration::from_secs(30)));
    let mut process = rig
        .launch(
            "text",
            Limits {
                idle: Duration::from_millis(300),
                ..Limits::default()
            },
        )
        .await;
    begin(&mut process).await;
    until_frame(&mut process, is_delta).await;
    assert_eq!(
        process.next_line().await.unwrap_err(),
        StepError::IdleTimeout(Duration::from_millis(300))
    );
    assert_eq!(process.finish().await.killed, Some(KillReason::IdleTimeout));

    let mut process = rig
        .launch(
            "text",
            Limits {
                max_line: 64,
                ..Limits::default()
            },
        )
        .await;
    let init = json!({"type": "control_request", "request_id": "quip-init",
        "request": {"subtype": "initialize", "sdkMcpServers": ["quip"]}});
    process.send(init.to_string().as_bytes()).await.unwrap();
    assert_eq!(
        process.next_line().await.unwrap_err(),
        StepError::LineTooLong(64)
    );
    assert_eq!(process.finish().await.killed, Some(KillReason::LineTooLong));

    rig.fake.push(anthropic::text(MODEL, "done"));
    let mut process = rig
        .launch(
            "hang_after_stop",
            Limits {
                exit_grace: Duration::from_millis(300),
                ..Limits::default()
            },
        )
        .await;
    let pid = process.pid();
    begin(&mut process).await;
    until_frame(&mut process, |frame| {
        frame["type"] == "stream_event" && frame["event"]["type"] == "message_stop"
    })
    .await;
    let started = Instant::now();
    let exit = process.finish().await;
    assert_eq!(exit.killed, Some(KillReason::ExitTimeout));
    assert!(started.elapsed() < Duration::from_secs(5));
    drop(exit);
    assert!(members(pid).is_empty());

    rig.fake.push(anthropic::text(MODEL, "loud"));
    let mut process = rig.launch("stderr_flood", Limits::default()).await;
    begin(&mut process).await;
    until_frame(&mut process, |frame| frame["type"] == "result").await;
    process.close_stdin();
    let exit = process.finish().await;
    assert!(exit.status.unwrap().success());
    let snapshot = rig.snapshot("x");
    let stderr = exit.stderr(&Scrubber::from_env(&snapshot));
    assert!(!stderr.is_empty() && stderr.len() <= 512);
    drop(exit);
    rig.no_steps_left().await;
}

/// The names under `run/`.
fn run_entries(rig: &Rig) -> std::collections::BTreeSet<String> {
    std::fs::read_dir(rig.root().join("run"))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().into_string().unwrap())
        .collect()
}

/// The names under the scratch root.
fn scratch_entries(rig: &Rig) -> std::collections::BTreeSet<String> {
    std::fs::read_dir(rig.scratch_root())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().into_string().unwrap())
        .collect()
}

/// The scratch directories of instances other than `rig.host`'s: before the
/// sweep, the dead daemon's.
fn others_scratch(rig: &Rig) -> Vec<String> {
    let own = rig
        .host
        .instance_dir()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap();
    scratch_entries(rig)
        .into_iter()
        .filter(|name| name != own)
        .collect()
}

/// The names live hosts keep under `run/`: each instance and its lock.
fn instances(hosts: &[&ClaudeSessionHost]) -> std::collections::BTreeSet<String> {
    hosts
        .iter()
        .flat_map(|host| {
            let name = host.instance_dir().file_name().unwrap().to_str().unwrap();
            [name.to_owned(), format!("{name}.lock")]
        })
        .collect()
}

/// The environment the daemon stand-in reads its orders from.
const DAEMON_ENV: &str = "QUIP_TEST_CLAUDE_SESSION_DAEMON";

/// Plays Quip's daemon for the tests below, in a process of its own: opens
/// the host, starts a step and its request, says so, and waits to be
/// killed. Does nothing unless a test started it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by the daemon-death tests"]
async fn daemon_stand_in() {
    let Ok(orders) = std::env::var(DAEMON_ENV) else {
        return;
    };
    let orders: Value = serde_json::from_str(&orders).unwrap();
    let path = |name: &str| PathBuf::from(orders[name].as_str().unwrap());
    let (host, _) = ClaudeSessionHost::open_with_scratch(path("root"), path("scratch")).unwrap();
    let snapshot = EnvView::from_vars(
        orders["env"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_owned())),
    );
    let session = session(&host);
    let program = find_claude(&snapshot).unwrap();
    let controls = controls();
    let mut process = host
        .launch(
            Launch {
                program: &program,
                session: &session,
                resume_at_final: false,
                system_prompt: SYSTEM,
                model: MODEL,
                controls: &controls,
                profile: Profile::UserConfig,
                setting_sources: SettingSources::None,
                audit: Audit::Records,
                cleanup_period_days: None,
                enabled_plugins: &[],
                snapshot: &snapshot,
            },
            Limits::default(),
        )
        .await
        .unwrap();
    begin(&mut process).await;
    if orders["wait_for_delta"] == true {
        until_frame(&mut process, is_delta).await;
    }
    println!("started {}", process.pid());
    tokio::time::sleep(Duration::from_secs(120)).await;
    drop(process);
}

/// Starts [`daemon_stand_in`] on `rig`'s state with `scenario`; returns it
/// and its step's pid.
fn start_daemon(rig: &Rig, snapshot: &EnvView, wait_for_delta: bool) -> (std::process::Child, u32) {
    use std::io::BufRead;
    let env: serde_json::Map<String, Value> = snapshot
        .iter()
        .map(|(name, value)| {
            (
                name.to_str().unwrap().to_owned(),
                Value::String(value.to_str().unwrap().to_owned()),
            )
        })
        .collect();
    let orders = json!({"root": rig.root(), "scratch": rig.scratch_root(), "env": env,
        "wait_for_delta": wait_for_delta});
    let mut daemon = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "daemon_stand_in", "--ignored", "--nocapture"])
        .env(DAEMON_ENV, orders.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = std::io::BufReader::new(daemon.stdout.take().unwrap());
    let line = stdout
        .lines()
        .map_while(Result::ok)
        .find(|line| line.starts_with("started "))
        .expect("the stand-in starts its step");
    let pid = line["started ".len()..].trim().parse().unwrap();
    (daemon, pid)
}

/// When Quip's daemon dies, the step's stdin and stdout close. Like Claude
/// Code 2.1.341, the fake finishes the request it is making and then exits
/// by itself; only its directory is left, for the start-up sweep.
#[tokio::test(flavor = "multi_thread")]
async fn a_step_outlives_a_dead_daemon_only_until_its_request_ends() {
    let rig = Rig::new().await;
    rig.fake.push(slow_text(Duration::from_secs(2)));
    let (mut daemon, pid) = start_daemon(&rig, &rig.snapshot("text"), true);
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    let died = Instant::now();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(running(pid), "stdin EOF doesn't end a request in flight");
    until("the step exits once its request ends", || !running(pid)).await;
    assert!(
        died.elapsed() >= Duration::from_secs(1),
        "it waited for the rest of the stream"
    );

    assert!(has_leftovers(&rig.root()));
    assert_eq!(others_scratch(&rig).len(), 1, "the dead daemon's scratch");
    let (host, report) = rig.reopen();
    assert_eq!(
        report,
        SweepReport {
            instances: 1,
            steps: 1,
            killed: 0,
            failed: 0,
            backups: 0,
        }
    );
    assert!(!has_leftovers(&rig.root()));
    assert_eq!(run_entries(&rig), instances(&[&rig.host, &host]));
    assert!(
        others_scratch(&rig).is_empty(),
        "the sweep removed its scratch"
    );
}

/// A step whose request never ends outlives its dead daemon; the next
/// start's sweep kills its whole group and removes its directory.
#[tokio::test(flavor = "multi_thread")]
async fn the_start_up_sweep_kills_what_a_dead_daemon_left_running() {
    let rig = Rig::new().await;
    rig.fake.push(held());
    let snapshot = rig.snapshot("text").with("FAKE_CLAUDE_GRANDCHILD", "1");
    let (mut daemon, pid) = start_daemon(&rig, &snapshot, false);
    until("the request is in flight", || {
        rig.fake.requests().len() == 1
    })
    .await;
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    let grandchild = rig.records()[0]["grandchild"].as_u64().unwrap() as u32;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(running(pid), "a held request keeps the step alive");
    assert!(running(grandchild));

    let dead = others_scratch(&rig);
    assert_eq!(dead.len(), 1, "the dead daemon's scratch");
    let socket = rig
        .scratch_root()
        .join(&dead[0])
        .join(format!("1/cc-socks/{pid}.sock"));
    assert!(socket.exists(), "its step's socket is in its scratch");
    let (host, report) = rig.reopen();
    assert_eq!(
        report,
        SweepReport {
            instances: 1,
            steps: 1,
            killed: 1,
            failed: 0,
            backups: 0,
        }
    );
    until("the step is killed", || !running(pid)).await;
    until("its grandchild too", || !running(grandchild)).await;
    assert!(members(pid).is_empty());
    assert_eq!(run_entries(&rig), instances(&[&rig.host, &host]));
    assert!(
        others_scratch(&rig).is_empty(),
        "the sweep removed its scratch"
    );
    assert_eq!(std::fs::read_dir(rig.shared_socks()).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(rig.session_runtime()).unwrap().count(), 0);
}

/// The sweep signals a recorded group only when its leader is the process
/// the record names: a reused process id, or a record without a start
/// time, is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn the_sweep_never_signals_a_process_that_reused_the_id() {
    use std::os::unix::process::CommandExt;
    let rig = Rig::new().await;
    let mut bystander = std::process::Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = bystander.id();
    let run = rig.root().join("run");
    for (instance, start) in [
        ("0190aaaa", json!("macos:1.000001")),
        ("0190bbbb", json!("linux:boot:1")),
        ("0190cccc", Value::Null),
    ] {
        let step = run.join(instance).join("step-1");
        std::fs::create_dir_all(&step).unwrap();
        let record = json!({"version": 1, "pid": pid, "pgid": pid, "start": start});
        std::fs::write(step.join(PID_FILE), record.to_string()).unwrap();
    }
    let (_host, report) = rig.reopen();
    assert_eq!(report.instances, 3);
    assert_eq!(report.steps, 3);
    assert_eq!(report.killed, 0);
    assert!(running(pid));
    bystander.kill().unwrap();
    bystander.wait().unwrap();
}

/// Opt-in, zero tokens: the real `claude` at `QUIP_TEST_CLAUDE_BIN` in the
/// calibration profile (a fresh `HOME` and config dir, a dummy key) against
/// `FakeAnthropic`, under a sandbox that allows only loopback connections on
/// macOS. It closes CT §8.3's assumption about stdin EOF and §13's about
/// memory: with stdin closed mid-request, Claude Code finishes the request
/// and exits; with the request held, it stays until killed. It prints the
/// peak memory, and checks that the shared `/tmp/claude-<uid>` gains nothing.
///
/// It also checks where Claude Code binds its messaging socket: in the
/// step's scratch, `CLAUDE_CODE_TMPDIR/cc-socks/<pid>.sock`, while the step
/// runs, even with `XDG_RUNTIME_DIR` set (to a decoy here, as a Linux
/// session's would be), and never as `<pid>.sock` in a shared directory,
/// `/tmp/cc-socks*`, `$TMPDIR/cc-socks` or `/run/user/<uid>/cc-socks`,
/// including after the held step is killed. A socket it finds there for its
/// own step it removes before failing.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs QUIP_TEST_CLAUDE_BIN; run with --ignored"]
async fn the_real_claude_finishes_its_request_after_stdin_closes() {
    let binary = std::env::var_os("QUIP_TEST_CLAUDE_BIN")
        .expect("set QUIP_TEST_CLAUDE_BIN to a Claude Code binary to run this test");
    let binary = std::fs::canonicalize(binary).unwrap();
    let rig = Rig::new().await;
    let calibration = rig.host.calibration_dirs().unwrap();
    let snapshot = EnvView::from_vars([
        ("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"),
        ("SHELL", "/bin/sh"),
        ("LANG", "en_US.UTF-8"),
    ]);
    let profile = Profile::Calibration {
        home: calibration.home(),
        config_dir: calibration.config_dir(),
        base_url: rig.fake.base_url(),
    };
    let session = rig.session();
    let controls = controls();
    let shared_tmp = PathBuf::from(format!(
        "/tmp/claude-{}",
        rustix::process::geteuid().as_raw()
    ));
    let shared = || -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&shared_tmp)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let shared_before = shared();
    let uid = rustix::process::geteuid().as_raw();
    let decoy = rig.session_runtime();
    std::fs::set_permissions(&decoy, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let mut shared_socks: Vec<PathBuf> = vec![
        "/tmp/cc-socks".into(),
        format!("/tmp/cc-socks-{uid}").into(),
        std::env::temp_dir().join("cc-socks"),
        format!("/run/user/{uid}/cc-socks").into(),
        decoy.join("cc-socks"),
    ];
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        shared_socks.push(PathBuf::from(runtime).join("cc-socks"));
    }
    // Removes and returns this step's sockets in a shared directory.
    let strays = |pid: u32| -> Vec<PathBuf> {
        shared_socks
            .iter()
            .map(|dir| dir.join(format!("{pid}.sock")))
            .filter(|path| std::fs::symlink_metadata(path).is_ok())
            .inspect(|path| {
                let _ = std::fs::remove_file(path);
            })
            .collect()
    };
    for held_request in [false, true] {
        rig.fake.push(if held_request {
            held()
        } else {
            slow_text(Duration::from_secs(3))
        });
        let (step, mut command) = rig
            .host
            .prepare(&Launch {
                program: &binary,
                session: &session,
                resume_at_final: false,
                system_prompt: SYSTEM,
                model: MODEL,
                controls: &controls,
                profile: profile.clone(),
                setting_sources: SettingSources::None,
                audit: if held_request {
                    Audit::DebugLog
                } else {
                    Audit::Records
                },
                cleanup_period_days: None,
                enabled_plugins: &[],
                snapshot: &snapshot,
            })
            .unwrap();
        let cc_tmp = step.cc_tmp();
        let step_dir = step.path().to_owned();
        let debug_file = step.debug_file();
        // A session's runtime directory, first, as a snapshot's variable
        // would be: the step's own value comes after it and wins.
        command.env.insert(
            0,
            ("XDG_RUNTIME_DIR".into(), decoy.clone().into_os_string()),
        );
        if cfg!(target_os = "macos") {
            let profile = format!(
                "(version 1)(allow default)(deny network-outbound)\
                 (allow network-outbound (remote ip \"localhost:*\"))\
                 (deny file-write* (subpath \"{home}/.claude\"))\
                 (deny file-write* (literal \"{home}/.claude.json\"))",
                home = std::env::var("HOME").unwrap_or_default()
            );
            let mut args = vec![
                "-p".into(),
                profile.into(),
                command.program.into_os_string(),
            ];
            args.append(&mut command.args);
            command.args = args;
            command.program = "/usr/bin/sandbox-exec".into();
        }
        let mut process = StepProcess::spawn(command, step, Limits::default())
            .await
            .unwrap();
        let pid = process.pid();
        let init = json!({"type": "control_request", "request_id": "quip-init",
            "request": {"subtype": "initialize", "sdkMcpServers": ["quip"]}});
        process.send(init.to_string().as_bytes()).await.unwrap();
        let user = json!({"type": "user", "uuid": Uuid::new_v4(), "parent_tool_use_id": null,
            "message": {"role": "user", "content": [{"type": "text", "text": "And in Tokyo?"}]}});
        process.send(user.to_string().as_bytes()).await.unwrap();
        let mut closed_at = None;
        let mut result_after_close = false;
        let mut socket_checked = false;
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if !socket_checked && rig.fake.requests().len() == usize::from(held_request) + 1 {
                // The request is in flight, so Claude Code is long set up.
                socket_checked = true;
                let stray = strays(pid);
                assert!(stray.is_empty(), "the socket went to {stray:?}");
                let socket = cc_tmp.join(format!("cc-socks/{pid}.sock"));
                assert!(
                    std::fs::symlink_metadata(&socket)
                        .is_ok_and(|metadata| metadata.file_type().is_socket()),
                    "no socket in the step's scratch"
                );
                if held_request {
                    // Claude Code appends to the owner-only debug log Quip
                    // made, and keeps its mode.
                    assert_eq!(mode(&step_dir), 0o700);
                    assert_eq!(mode(&debug_file), 0o600);
                    assert!(std::fs::metadata(&debug_file).unwrap().len() > 0);
                }
            }
            if held_request && closed_at.is_none() && rig.fake.requests().len() == 2 {
                process.close_stdin();
                closed_at = Some(Instant::now());
            }
            let line = tokio::time::timeout(Duration::from_millis(200), process.next_line()).await;
            let Ok(line) = line else {
                if held_request && closed_at.is_some_and(|at| at.elapsed() > Duration::from_secs(5))
                {
                    break;
                }
                continue;
            };
            let Some(line) = line.unwrap() else { break };
            let frame: Value = serde_json::from_slice(&line).unwrap();
            match frame["type"].as_str() {
                Some("control_request") if closed_at.is_none() => {
                    let request = &frame["request"];
                    let message = &request["message"];
                    let response = match message["method"].as_str() {
                        Some("initialize") => json!({"jsonrpc": "2.0", "id": message["id"],
                            "result": {"protocolVersion": message["params"]["protocolVersion"],
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "quip", "version": "0"}}}),
                        Some("tools/list") => {
                            json!({"jsonrpc": "2.0", "id": message["id"], "result": {"tools": []}})
                        }
                        _ => json!({"jsonrpc": "2.0", "id": message["id"].clone(), "result": {}}),
                    };
                    let answer = if request["subtype"] == "mcp_message" {
                        json!({"type": "control_response", "response": {"subtype": "success",
                            "request_id": frame["request_id"],
                            "response": {"mcp_response": response}}})
                    } else {
                        json!({"type": "control_response", "response": {"subtype": "error",
                            "request_id": frame["request_id"], "error": "unsupported"}})
                    };
                    process.send(answer.to_string().as_bytes()).await.unwrap();
                }
                Some("stream_event") if is_delta(&frame) && closed_at.is_none() => {
                    process.close_stdin();
                    closed_at = Some(Instant::now());
                }
                Some("result") if closed_at.is_some() => result_after_close = true,
                _ => {}
            }
        }
        let closed_at = closed_at.expect("the request started");
        assert!(socket_checked, "the socket was looked for");
        if held_request {
            assert!(running(pid), "a held request keeps claude alive after EOF");
            drop(process);
            until("the group is gone", || members(pid).is_empty()).await;
            until("the scratch is gone", || !cc_tmp.exists()).await;
            let stray = strays(pid);
            assert!(stray.is_empty(), "the killed step left {stray:?}");
        } else {
            assert!(result_after_close, "the request finished after EOF");
            let exit = process.finish().await;
            let after = closed_at.elapsed();
            assert!(after >= Duration::from_secs(2), "{after:?}");
            assert!(exit.status.unwrap().success());
            println!(
                "peak memory {} MiB",
                exit.peak_rss.unwrap_or_default() / (1024 * 1024)
            );
        }
    }
    assert_eq!(rig.fake.requests().len(), 2, "one request per step");
    assert_eq!(
        shared(),
        shared_before,
        "nothing in the shared /tmp/claude-<uid>"
    );
    drop(calibration);
    rig.no_steps_left().await;
}
