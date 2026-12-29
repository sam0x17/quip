use super::*;
use quip_types::*;
use std::{fs, os::unix::fs::PermissionsExt};

/// What a test's content carries and a trace must not.
const MARKER: &str = "⟦perf-trace-marker⟧";

fn records(path: &Path) -> Vec<Record> {
    read_file(path)
        .unwrap()
        .into_iter()
        .map(|record| record.unwrap())
        .collect()
}

/// A trace that lives as long as the test binary, as the process's own does.
fn leaked(directory: &Path, role: &'static str) -> &'static Trace {
    Box::leak(Box::new(Trace::open(directory, role).unwrap()))
}

#[test]
fn tracing_is_off_unless_the_variable_names_a_usable_directory() {
    let unset = start_from(None, "tui");
    assert!(!unset.is_tracing());
    assert!(unset.error().is_none());
    // A refused directory leaves the process untraced, with the reason.
    let refused = start_from(Some("relative/trace".into()), "tui");
    assert!(!refused.is_tracing());
    let error = refused.error().expect("a reason").to_string();
    assert!(error.contains("not an absolute path"), "{error}");
    assert!(error.contains("tracing is off"), "{error}");
    if std::env::var_os(VARIABLE).is_none() {
        assert!(get().is_none());
    }
    mark("nothing records this");
}

#[test]
fn the_trace_clock_is_the_clock_instants_read() {
    // A reading of the trace clock lies between the instants around it, so
    // a second measures the same on both clocks, give or take the gaps
    // between the readings and their rounding to whole microseconds. macOS's
    // CLOCK_MONOTONIC gains on them by the rate time synchronization slews
    // the calendar clock: 9 µs a second on a workstation, about 500 on a
    // hosted runner.
    let read = || {
        (0..16)
            .map(|_| {
                let before = std::time::Instant::now();
                let t_us = now_us();
                (before, t_us, std::time::Instant::now())
            })
            .min_by_key(|(before, _, after)| *after - *before)
            .expect("readings")
    };
    let (first_before, first, first_after) = read();
    std::thread::sleep(Duration::from_secs(1));
    let (second_before, second, second_after) = read();
    let shortest = micros(second_before - first_after).saturating_sub(1);
    let longest = micros(second_after - first_before) + 1;
    assert!(
        (shortest..=longest).contains(&(second - first)),
        "the trace clock measured {} µs between instants {shortest} to {longest} µs apart",
        second - first
    );
}

#[test]
fn hostile_directories_are_refused_before_anything_is_written() {
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("real");
    fs::create_dir(&real).unwrap();
    let refusal = |path: &Path| match Trace::open(path, "daemon") {
        Ok(trace) => panic!(
            "{} was accepted as {}",
            path.display(),
            trace.path().display()
        ),
        Err(error) => error.to_string(),
    };
    assert!(refusal(Path::new("relative")).contains("not an absolute path"));
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(refusal(&link).contains("symbolic link"));
    let file = root.path().join("file");
    fs::write(&file, "").unwrap();
    assert!(refusal(&file).contains("not a directory"));
    assert!(refusal(&root.path().join("missing")).contains("cannot be read"));
    let open = root.path().join("open");
    fs::create_dir(&open).unwrap();
    fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(refusal(&open).contains("writable by every user"));
    if rustix::process::geteuid().as_raw() != 0 {
        assert!(refusal(Path::new("/")).contains("another user"));
    }
    assert_eq!(fs::read_dir(&real).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&open).unwrap().count(), 0);
    assert!(Trace::open(&real, "Daemon").is_err());
    assert!(Trace::open(&real, "").is_err());
}

#[test]
fn each_trace_gets_its_own_private_file_with_start_and_end_records() {
    let directory = tempfile::tempdir().unwrap();
    let first = Trace::open(directory.path(), "tui").unwrap();
    let second = Trace::open(directory.path(), "tui").unwrap();
    assert_ne!(first.path(), second.path());
    let pid = std::process::id();
    for trace in [&first, &second] {
        let name = trace.path().file_name().unwrap().to_str().unwrap();
        let suffix = name
            .strip_prefix(&format!("tui-{pid}-"))
            .and_then(|rest| rest.strip_suffix(".jsonl"))
            .unwrap_or_else(|| panic!("{name}"));
        assert_eq!(suffix.len(), 8, "{name}");
        assert!(
            suffix.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "{name}"
        );
        let mode = fs::metadata(trace.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
    }
    first.mark("attach_done");
    first.finish();
    first.mark("after the end");
    first.finish();
    let written = records(first.path());
    assert_eq!(written.len(), 3, "{written:?}");
    assert!(matches!(
        &written[0],
        Record::Start { role, pid: written_pid, .. } if role == "tui" && *written_pid == pid
    ));
    assert!(matches!(&written[1], Record::Mark { name, .. } if name == "attach_done"));
    assert_eq!(written[2], Record::End { dropped: 0 });
    second.finish();
    assert_eq!(records(second.path()).len(), 2);
}

#[test]
fn a_full_channel_drops_and_counts_and_the_end_record_reports_the_drops() {
    let directory = tempfile::tempdir().unwrap();
    let (resume, paused) = std::sync::mpsc::channel();
    let trace = Trace::open_paused(directory.path(), "daemon", 4, Some(paused)).unwrap();
    for _ in 0..10 {
        trace.mark("tick");
    }
    assert_eq!(trace.dropped(), 6);
    resume.send(()).unwrap();
    trace.finish();
    let written = records(trace.path());
    assert_eq!(written.len(), 1 + 4 + 1, "{written:?}");
    assert_eq!(written.last(), Some(&Record::End { dropped: 6 }));
    // Monotonic microseconds, shared with other processes.
    let marks: Vec<u64> = written
        .iter()
        .filter_map(|record| match record {
            Record::Mark { t_us, .. } => Some(*t_us),
            _ => None,
        })
        .collect();
    assert!(marks.windows(2).all(|pair| pair[0] <= pair[1]));
    assert!(marks.iter().all(|t_us| *t_us <= now_us()));
}

#[test]
fn a_cut_short_trace_reads_as_incomplete() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("tui-1-00000000.jsonl");
    fs::write(
        &path,
        "{\"kind\":\"start\",\"role\":\"tui\",\"pid\":1,\"t_us\":5}\n{\"kind\":\"ma",
    )
    .unwrap();
    let lines = read_file(&path).unwrap();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].is_ok());
    assert!(lines[1].is_err());
}

#[test]
fn action_names_come_from_the_frame_tag() {
    let session_id = SessionId::new();
    let run_id = RunId::new();
    let create = CommandRequest::new(Command::CreateSession {
        id: session_id,
        branch_id: BranchId::new(),
        parent_id: None,
        cwd: "/project".into(),
        name: "named".into(),
        environment: None,
        tools: None,
    });
    let actions = vec![
        ClientAction::GetSessionResources { session_id },
        ClientAction::ExpandPromptTemplate {
            session_id,
            input: "/template".into(),
            templates_only: false,
        },
        ClientAction::BindSession { session_id },
        ClientAction::ListEphemeral,
        ClientAction::ListUncertainEphemeralEffects {
            after: None,
            limit: 10,
        },
        ClientAction::Status,
        ClientAction::GetMcpStatus,
        ClientAction::GetExtensionStatus,
        ClientAction::ListExtensionCommands {
            session_id,
            reload: false,
        },
        ClientAction::GetDisplayProfile,
        ClientAction::GetChatModels { session_id },
        ClientAction::ListChatModels,
        ClientAction::GetSessionStats {
            session_id,
            aggregate_only: false,
        },
        ClientAction::GetSessionCard { session_id },
        ClientAction::ListSessionCards {
            ids: vec![session_id],
        },
        ClientAction::LatestSessionAt {
            cwd: "/project".into(),
        },
        ClientAction::GetGoalCard { session_id },
        ClientAction::Lifecycle(LifecycleCommand::Inspect),
        ClientAction::Engine(EngineCommand::Stop { force: true }),
        ClientAction::Execute(Box::new(create.clone())),
        ClientAction::StartTurn(Box::new(create.clone())),
        ClientAction::ResumeTurn(Box::new(create.clone())),
        ClientAction::CancelTurn(Box::new(create)),
        ClientAction::GetGoal {
            session_id,
            goal_id: None,
        },
        ClientAction::ListGoals {
            session_id,
            after: None,
            limit: 5,
        },
        ClientAction::ReadAgentInbox {
            session_id,
            after: 0,
            limit: 5,
            unread_only: true,
            newest_first: false,
            before: None,
        },
        ClientAction::GetMailboxSummary {
            gent_secrets: false,
            session_id,
        },
        ClientAction::ListJobs { session_id: None },
        ClientAction::KillJob {
            job_id: JobId::new(),
        },
        ClientAction::ListActivity,
        ClientAction::MonitorEngine,
        ClientAction::ListSessions { limit: 3 },
        ClientAction::ListSessionPage {
            before: None,
            limit: 100,
        },
        ClientAction::ListArchivedSessions {
            before: None,
            limit: 100,
        },
        ClientAction::ReadBlob {
            reference: BlobRef {
                sha256: "00".repeat(32),
                byte_length: 1,
                media_type: "text/plain".into(),
            },
            offset: 0,
            length: 1,
        },
        ClientAction::StoreTextBlob {
            base64: "aGk=".into(),
        },
        ClientAction::StoreImageBlob {
            base64: "aGk=".into(),
        },
        ClientAction::GetSession { session_id },
        ClientAction::GetBranch {
            branch_id: BranchId::new(),
        },
        ClientAction::GetRun { run_id },
        ClientAction::GetActiveRun { session_id },
        ClientAction::GetRunOrigin { run_id },
        ClientAction::GetQueuedInputs {
            session_id,
            branch_id: BranchId::new(),
        },
        ClientAction::GetTurnPreview {
            run_id,
            after: None,
        },
        ClientAction::ListRuns {
            session_id: Some(session_id),
            after: None,
            limit: 100,
        },
        ClientAction::GetTool {
            tool_id: ToolInvocationId::new(),
        },
        ClientAction::ListRunTools {
            run_id,
            after: None,
            limit: 100,
        },
        ClientAction::ReadBranch {
            branch_id: BranchId::new(),
            before: Some(NodeId::new()),
            limit: 100,
            compact: false,
        },
        ClientAction::ReadBranchAfter {
            branch_id: BranchId::new(),
            after: NodeId::new(),
            limit: 100,
        },
        ClientAction::ReadSessionTree {
            session_id,
            after: None,
            limit: 100,
        },
        ClientAction::GetSessionNode {
            session_id,
            node_id: NodeId::new(),
        },
        ClientAction::ReadEvents {
            after: 0,
            limit: 10,
        },
        ClientAction::ReadMail {
            session_id,
            after: 0,
            limit: 10,
        },
        ClientAction::GetMailbox { session_id },
    ];
    for action in actions {
        let expected = serde_json::to_value(&action).unwrap()["type"]
            .as_str()
            .unwrap()
            .to_owned();
        let request = ClientRequest {
            version: PROTOCOL_VERSION,
            request_id: CommandId::new(),
            action,
        };
        let mut frame = serde_json::to_vec(&request).unwrap();
        assert_eq!(action_of(&frame), expected);
        frame.push(b'\n');
        assert_eq!(action_of(&frame), expected);
    }
    // An action this build cannot decode keeps its own name, in any order.
    assert_eq!(
        action_of(br#"{"version":99,"request_id":"x","action":{"type":"read_branch_after","data":{"n":1}}}"#),
        "read_branch_after"
    );
    assert_eq!(
        action_of(br#"{"action":{"data":{"x":[1,2]},"type":"get_session"},"version":3}"#),
        "get_session"
    );
    assert_eq!(action_of(b"not json"), UNDECODABLE);
    assert_eq!(action_of(br#"{"version":3}"#), UNDECODABLE);
    // A tag is a name, never content.
    let hostile = format!(r#"{{"action":{{"type":"{MARKER}"}}}}"#);
    assert_eq!(action_of(hostile.as_bytes()), UNKNOWN);
    let long = format!(r#"{{"action":{{"type":"{}"}}}}"#, "a".repeat(65));
    assert_eq!(action_of(long.as_bytes()), UNKNOWN);
}

#[tokio::test]
async fn a_client_round_trip_records_sizes_and_times_without_content() {
    use crate::{Client, RuntimePaths, framing};
    use tokio::{io::BufReader, net::UnixListener};

    let root = tempfile::tempdir().unwrap();
    let traces = root.path().join("trace");
    fs::create_dir(&traces).unwrap();
    let trace = leaked(&traces, "tui");
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    fs::create_dir_all(&paths.state).unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    let daemon = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let frame = framing::read_frame(&mut stream).await.unwrap().unwrap();
        let request: ClientRequest = serde_json::from_slice(&frame).unwrap();
        let response = ServerResponse {
            version: request.version,
            request_id: request.request_id,
            result: Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                format!("refused {MARKER}"),
            )),
        };
        let encoded = framing::encode_frame(&response).unwrap();
        framing::write_encoded(stream.get_mut(), &encoded)
            .await
            .unwrap();
        (frame.len(), encoded.len() - 1)
    });
    let mut client = Client::connect(&paths).await.unwrap();
    let request = ClientRequest {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        action: ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: format!("/home/someone/{MARKER}"),
            name: MARKER.into(),
            environment: None,
            tools: None,
        }))),
    };
    let response = client.exchange_traced(request, Some(trace)).await.unwrap();
    assert!(response.result.is_err());
    let (request_bytes, response_bytes) = daemon.await.unwrap();
    trace.finish();
    let text = fs::read_to_string(trace.path()).unwrap();
    assert!(!text.contains(MARKER), "{text}");
    assert!(!text.contains("someone"), "{text}");
    let written = records(trace.path());
    let [
        Record::Start { .. },
        Record::Ipc(ipc),
        Record::End { dropped: 0 },
    ] = written.as_slice()
    else {
        panic!("{written:?}");
    };
    assert_eq!(ipc.action, "execute");
    assert_eq!(ipc.req_bytes, Some(request_bytes as u64));
    assert_eq!(ipc.resp_bytes, response_bytes as u64);
    assert!(ipc.rtt_us.is_some());
    assert_eq!(ipc.decode_us, None);
    assert_eq!(ipc.record_bytes, None);
}

#[cfg(feature = "server")]
#[tokio::test]
async fn daemon_requests_count_the_record_bytes_of_the_jobs_they_wait_for() {
    use daemon::{Job, Request, connection};

    let root = tempfile::tempdir().unwrap();
    let trace = leaked(root.path(), "daemon");
    let mut store = quip_store::Store::in_memory().unwrap();
    let session_id = SessionId::new();
    store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: session_id,
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: format!("/home/someone/{MARKER}"),
                name: MARKER.into(),
                environment: None,
                tools: None,
            }),
            1,
        )
        .unwrap();
    let store = std::sync::Mutex::new(store);
    let frame = serde_json::to_vec(&ClientRequest {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        action: ClientAction::GetSession { session_id },
    })
    .unwrap();
    // `connection` only opens the slot when the process traces; the test
    // opens it itself, as a traced daemon's connections run.
    let read = |store: &std::sync::Mutex<quip_store::Store>| {
        let session = store.lock().unwrap().get_session(session_id).unwrap();
        assert_eq!(session.name, MARKER);
    };
    daemon::REQUEST
        .scope(std::cell::RefCell::new(None), async {
            let mut request = Request::begin_with(trace, &frame);
            request.decoded();
            // Two jobs, as a request that reads twice queues them.
            Job::run(Some(Job::begin_with(trace)), || read(&store));
            Job::run(Some(Job::begin_with(trace)), || read(&store));
            request.handled();
            request.finish(321);
            // Work after the request belongs to no request.
            Job::run(Some(Job::begin_with(trace)), || read(&store));
        })
        .await;
    // A connection of an untraced process runs as it did.
    assert_eq!(connection(|| async { 7 }).await, 7);
    Job::run(Some(Job::begin_with(trace)), || read(&store));
    trace.finish();

    let text = fs::read_to_string(trace.path()).unwrap();
    assert!(!text.contains(MARKER), "{text}");
    assert!(!text.contains(&session_id.to_string()), "{text}");
    let written = records(trace.path());
    let jobs: Vec<&JournalJob> = written
        .iter()
        .filter_map(|record| match record {
            Record::Journal(job) => Some(job),
            _ => None,
        })
        .collect();
    let actions: Vec<&str> = jobs.iter().map(|job| job.action.as_str()).collect();
    assert_eq!(
        actions,
        ["get_session", "get_session", EXECUTOR, EXECUTOR],
        "{written:?}"
    );
    let per_read = jobs[0].record_bytes;
    assert!(per_read > 0);
    assert!(jobs.iter().all(|job| job.record_bytes == per_read));
    let [ipc] = written
        .iter()
        .filter_map(|record| match record {
            Record::Ipc(ipc) => Some(ipc),
            _ => None,
        })
        .collect::<Vec<_>>()[..]
    else {
        panic!("{written:?}");
    };
    assert_eq!(ipc.action, "get_session");
    assert_eq!(ipc.record_bytes, Some(2 * per_read));
    assert_eq!(ipc.jobs, Some(2));
    assert_eq!(ipc.resp_bytes, 321);
    assert!(ipc.decode_us.is_some() && ipc.handle_us.is_some() && ipc.encode_us.is_some());
    assert_eq!(ipc.rtt_us, None);
    assert_eq!(written.last(), Some(&Record::End { dropped: 0 }));
}

/// A connection and a control request hold their work once, whether or
/// not the process traces: `serve` wraps every connection's future.
#[cfg(feature = "server")]
#[test]
fn daemon_scopes_hold_their_work_once() {
    use std::{hint::black_box, mem::size_of_val};

    async fn large() -> usize {
        let buffer = black_box([1_u8; 10_240]);
        tokio::task::yield_now().await;
        buffer.iter().map(|byte| usize::from(*byte)).sum()
    }
    let work = size_of_val(&large());
    for (scope, size) in [
        ("connection", size_of_val(&daemon::connection(large))),
        (
            "caller",
            size_of_val(&daemon::Caller::default().scope(large)),
        ),
    ] {
        assert!(
            size <= work + 256,
            "{scope} takes {size} bytes for {work} bytes of work"
        );
    }
}

/// Names the directory of [`served_attach_helper`]'s daemon.
#[cfg(feature = "server")]
const SERVED_ROOT: &str = "QUIP_PERF_TRACE_TEST_ROOT";

/// The hooks a traced daemon's connections run through (`serve`'s
/// connection scope, the connection's own journal jobs, `JournalHandle::call`
/// and the supervisor's handling of a control request) attribute the record
/// bytes each request waited for to that request. The process-wide trace
/// starts only from the environment, so the daemon runs in a child process.
/// The daemon's trace also takes the executor's spans.
#[cfg(feature = "server")]
#[test]
fn a_served_attach_counts_the_record_bytes_each_request_waited_for() {
    // A short root keeps the socket path within macOS's limit.
    let root = tempfile::Builder::new()
        .prefix("quip-trace-")
        .tempdir_in("/tmp")
        .unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let traces = root.path().join("trace");
    for directory in ["state", "config", "trace"] {
        fs::create_dir(root.path().join(directory)).unwrap();
        fs::set_permissions(
            root.path().join(directory),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }
    let (_, module) = module_path!().split_once("::").unwrap();
    let helper = format!("{module}::served_attach_helper");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &helper, "--ignored", "--nocapture"])
        .env(VARIABLE, &traces)
        .env(SERVED_ROOT, root.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let files: Vec<PathBuf> = fs::read_dir(&traces)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [path] = files.as_slice() else {
        panic!("one trace was expected: {files:?}");
    };
    let text = fs::read_to_string(path).unwrap();
    assert!(!text.contains(MARKER), "{text}");
    let written = records(path);
    assert!(
        matches!(written.first(), Some(Record::Start { role, .. }) if role == "daemon"),
        "{written:?}"
    );
    assert_eq!(written.last(), Some(&Record::End { dropped: 0 }));
    // The helper's span, outside any run, through the daemon's sink.
    let spans: Vec<&Span> = written
        .iter()
        .filter_map(|record| match record {
            Record::Span(span) => Some(span),
            _ => None,
        })
        .collect();
    assert!(
        matches!(spans[..], [span] if span.name == "commit" && span.run == 0 && span.parent.is_none()),
        "{spans:?}"
    );
    // The helper's client shares the process, so its round trips are here
    // too; the daemon's records are the ones with decode times.
    let served: Vec<&Ipc> = written
        .iter()
        .filter_map(|record| match record {
            Record::Ipc(ipc) if ipc.decode_us.is_some() => Some(ipc),
            _ => None,
        })
        .collect();
    let jobs: Vec<&JournalJob> = written
        .iter()
        .filter_map(|record| match record {
            Record::Journal(job) => Some(job),
            _ => None,
        })
        .collect();
    // `bind_session` reads through `JournalHandle::call`, `read_branch`
    // through the connection's own job and `get_chat_models` through the
    // supervisor.
    for action in ["bind_session", "read_branch", "get_chat_models"] {
        let [ipc] = served
            .iter()
            .filter(|ipc| ipc.action == action)
            .collect::<Vec<_>>()[..]
        else {
            panic!("one {action} request was expected: {served:?}");
        };
        let bytes = ipc.record_bytes.unwrap();
        assert!(bytes > 0, "{ipc:?}");
        assert!(ipc.jobs.unwrap() >= 1, "{ipc:?}");
        let tagged: u64 = jobs
            .iter()
            .filter(|job| job.action == action)
            .map(|job| job.record_bytes)
            .sum();
        assert_eq!(tagged, bytes, "{action}: {jobs:?}");
    }
    let read_branch = served
        .iter()
        .find(|ipc| ipc.action == "read_branch")
        .unwrap();
    // The page is the stored nodes, so its records are most of it.
    assert!(
        read_branch.record_bytes.unwrap() * 2 >= read_branch.resp_bytes,
        "{read_branch:?}"
    );
    assert!(read_branch.resp_bytes > 40 * MARKER.len() as u64);
    // No job ran for a request without its tag.
    for ipc in &served {
        let from = ipc.t_us + ipc.decode_us.unwrap();
        let to = from + ipc.handle_us.unwrap();
        for job in jobs.iter().filter(|job| job.action == EXECUTOR) {
            let queued = job.t_us.saturating_sub(job.queue_us);
            assert!(
                !(from <= queued && job.t_us + job.run_us <= to),
                "{} waited for an untagged job: {job:?}",
                ipc.action
            );
        }
    }
}

/// The daemon and client of
/// [`a_served_attach_counts_the_record_bytes_each_request_waited_for`]:
/// a chat of 40 messages, then the reads of an attach. Any other run passes
/// over it.
#[cfg(feature = "server")]
#[tokio::test]
#[ignore = "subprocess helper for a_served_attach_counts_the_record_bytes_each_request_waited_for"]
async fn served_attach_helper() {
    use crate::{Client, RuntimePaths};
    use std::time::Duration;

    let Some(root) = std::env::var_os(SERVED_ROOT).map(PathBuf::from) else {
        return;
    };
    assert!(
        std::env::var_os(VARIABLE).is_some(),
        "the parent test sets the trace directory"
    );
    let paths = RuntimePaths::new(root.join("state"), root.join("config")).unwrap();
    // Never contacted: the requests below read the journal only.
    let config = crate::ExecutionConfig::qwen(
        "http://127.0.0.1:9/v1",
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    let (shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
    let daemon = tokio::spawn(crate::serve_with_executor(paths.clone(), config, async {
        let _ = stopped.await;
    }));
    let mut client = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(client) = Client::connect(&paths).await {
                break client;
            }
            assert!(!daemon.is_finished(), "the daemon stopped");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the daemon accepts clients");
    // The daemon's trace opened with the executor's span sink.
    assert!(quip_agent::perf::installed());
    quip_agent::perf::time(quip_agent::perf::Kind::Commit, || ());
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let mut commands = vec![Command::CreateSession {
        id: session_id,
        branch_id,
        parent_id: None,
        cwd: format!("/home/someone/{MARKER}"),
        name: MARKER.into(),
        environment: None,
        tools: None,
    }];
    // Each append raises the branch's context revision by one.
    commands.extend((0..40).map(|index| Command::AppendNode {
        session_id,
        branch_id,
        expected_revision: index,
        id: NodeId::new(),
        payload: NodePayload::Message(quip_types::Message::text(
            Role::User,
            format!("{MARKER} message {index}"),
        )),
        lease: None,
        consume_mail: None,
    }));
    for command in commands {
        let request = ClientAction::Execute(Box::new(CommandRequest::new(command)));
        let result = client.request(request).await.unwrap();
        assert!(matches!(result, ServerResult::Command(_)), "{result:?}");
    }
    for action in [
        ClientAction::BindSession { session_id },
        ClientAction::ReadBranch {
            branch_id,
            before: None,
            limit: 100,
            compact: false,
        },
        ClientAction::GetChatModels { session_id },
    ] {
        client.request(action).await.unwrap();
    }
    drop(client);
    shutdown.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), daemon)
        .await
        .expect("the daemon stops")
        .unwrap()
        .unwrap();
}
