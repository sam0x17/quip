#![cfg(feature = "native")]

mod common;

use common::{Fixture, text};
use quip_tools::{
    Cancellation, NativeTools, ObserverFuture, ProcessObserver, SESSION_ID_VARIABLE, ToolError,
};
use quip_types::{BlobRef, ContentBlock, ProcessIdentity};
use serde_json::json;
use std::{
    fs,
    io::Read,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::oneshot;

fn assert_reaped(pid: u32) {
    let pid = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
    assert_eq!(
        rustix::process::waitid(
            rustix::process::WaitId::Pid(pid),
            rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOHANG,
        )
        .unwrap_err(),
        rustix::io::Errno::CHILD,
        "the shell must already have been reaped",
    );
}

async fn wait_until_reaped(pid: u32) {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    let pid = Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match waitid(WaitId::Pid(pid), options) {
                Err(rustix::io::Errno::CHILD) => break,
                Ok(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(error) => panic!("unexpected wait error: {error}"),
            }
        }
    })
    .await
    .expect("released child should be reaped without stopping its host");
}

#[tokio::test]
async fn shell_uses_only_snapshot_environment_cwd_and_eof_stdin() {
    let mut fixture = Fixture::new();
    fixture
        .context
        .environment
        .push(("STRAPON_EXPLICIT".into(), "value with spaces".into()));
    fixture
        .context
        .environment
        .push(("PWD".into(), "/wrong-place".into()));
    let result = fixture.call("bash", json!({"command": "printf '%s\\n' \"$STRAPON_EXPLICIT\" \"$PWD\"; if read ignored; then exit 9; fi; printf '%s\\n' \"${USER-unset}\"; pwd"})).await.unwrap();
    assert!(!result.is_error, "{}", text(&result));
    assert_eq!(result.structured_content["exit_code"], 0);
    assert_eq!(result.structured_content["outcome_unknown"], false);
    let cwd = fixture.context.cwd.to_str().unwrap();
    assert_eq!(
        text(&result),
        format!("value with spaces\n{cwd}\nunset\n{cwd}\n")
    );
    let identities = fixture.observer.processes.lock().unwrap();
    assert_eq!(identities.len(), 1);
    let process = &identities[0];
    assert!(process.pid > 0);
    assert_eq!(process.process_group, Some(process.pid));
    assert!(!process.start_identity.is_empty() && !process.boot_identity.is_empty());
    assert_reaped(process.pid);
}

#[tokio::test]
async fn the_chat_id_replaces_a_captured_one_for_tools_and_user_shell_commands() {
    let mut fixture = Fixture::new();
    // A client started inside another chat's shell captures that chat's id.
    fixture.context.environment.push((
        SESSION_ID_VARIABLE.into(),
        "captured-from-the-client".into(),
    ));
    fixture.context.set_session_id("chat-0001");
    fixture.context.set_session_id("chat-0002");
    let named: Vec<_> = fixture
        .context
        .environment
        .iter()
        .filter(|(name, _)| name == SESSION_ID_VARIABLE)
        .collect();
    assert_eq!(named.len(), 1, "one value, never a duplicate");
    let command = "printf '%s' \"$QUIP_SESSION_ID\"";
    let result = fixture
        .call("bash", json!({"command": command}))
        .await
        .unwrap();
    assert_eq!(text(&result), "chat-0002");
    let result = fixture
        .tools
        .user_shell(command.into(), &fixture.context, Cancellation::new())
        .await
        .unwrap();
    assert_eq!(text(&result), "chat-0002");
}

#[tokio::test]
async fn fast_commands_and_nonzero_stderr_are_recorded() {
    let fixture = Fixture::new();
    for _ in 0..12 {
        let result = fixture
            .call("bash", json!({"command":"printf fast"}))
            .await
            .unwrap();
        assert_eq!(text(&result), "fast");
        assert!(!result.is_error);
    }
    let failed = fixture
        .call(
            "bash",
            json!({"command":"printf EXPECTED_FAILURE >&2; exit 7"}),
        )
        .await
        .unwrap();
    assert!(failed.is_error);
    assert_eq!(failed.structured_content["exit_code"], 7);
    assert_eq!(failed.structured_content["outcome_unknown"], false);
    assert_eq!(text(&failed), "EXPECTED_FAILURE");
}

#[tokio::test]
async fn truncation_and_invalid_utf8_keep_full_raw_bytes() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_bytes = 128;
    fixture.context.limits.max_inline_lines = 3;
    let result = fixture.call("bash", json!({"command":"i=0; while [ $i -lt 40 ]; do printf 'line-%s\\n' \"$i\"; i=$((i+1)); done"})).await.unwrap();
    assert_eq!(text(&result), "line-37\nline-38\nline-39\n");
    assert_eq!(result.structured_content["display_truncated"], true);
    let reference = result.full_output.as_ref().unwrap();
    let expected = (0..40).map(|i| format!("line-{i}\n")).collect::<String>();
    assert_eq!(fixture.artifacts.bytes(reference), expected.as_bytes());
    let invalid = fixture
        .call("bash", json!({"command":"printf '\\377\\000raw'"}))
        .await
        .unwrap();
    assert_eq!(invalid.structured_content["invalid_utf8"], true);
    assert_eq!(
        fixture
            .artifacts
            .bytes(invalid.full_output.as_ref().unwrap()),
        b"\xff\0raw"
    );
}

#[derive(Default)]
struct FailingSink {
    attempted: AtomicBool,
}

impl quip_tools::ArtifactSink for FailingSink {
    fn store(&self, _: &str, _: &mut dyn Read, _: u64) -> Result<BlobRef, ToolError> {
        self.attempted.store(true, Ordering::SeqCst);
        Err(ToolError::Artifact("injected storage failure".into()))
    }

    fn open(&self, _: &BlobRef) -> Result<Box<dyn Read + Send>, ToolError> {
        unreachable!("no output was stored")
    }
}

fn failing_storage() -> (Fixture, Arc<FailingSink>) {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_bytes = 128;
    let sink = Arc::new(FailingSink::default());
    fixture.context.artifacts = sink.clone();
    (fixture, sink)
}

fn assert_failed_storage(result: &quip_tools::ToolResult, tail: &str) {
    assert!(result.is_error);
    let details = &result.structured_content;
    assert_eq!(details["outcome_unknown"], false);
    assert_eq!(details["output_complete"], false);
    assert_eq!(details["output_store_failed"], true);
    assert_eq!(details["display_truncated"], true);
    assert_eq!(details["display_bytes"], tail.len());
    assert!(result.full_output.is_none());
    assert!(
        result
            .content
            .iter()
            .all(|block| matches!(block, ContentBlock::Text { .. }))
    );
    assert_eq!(result.content[0], ContentBlock::text(tail));
}

#[tokio::test]
async fn failed_output_storage_keeps_the_model_shell_exit_and_tail_without_replay() {
    for code in [0, 7] {
        for tools in [NativeTools::new(), NativeTools::new().with_shell_guard()] {
            let (mut fixture, sink) = failing_storage();
            fixture.tools = tools;
            let command = format!("printf x >> runs; printf '%0256d-END' 0; exit {code}");
            let result = fixture
                .call("bash", json!({"command": command}))
                .await
                .unwrap();
            assert!(sink.attempted.load(Ordering::SeqCst));
            assert_eq!(fs::read(fixture.context.cwd.join("runs")).unwrap(), b"x");
            assert_eq!(fixture.observer.processes.lock().unwrap().len(), 1);
            assert_failed_storage(&result, &format!("{}-END", "0".repeat(124)));
            assert_eq!(result.structured_content["exit_code"], code);
            assert_eq!(result.structured_content["output_limit"], false);
            assert_eq!(result.structured_content["captured_bytes"], 260);
        }
    }
}

#[tokio::test]
async fn failed_output_storage_preserves_a_verified_capture_limit_stop() {
    let (mut fixture, sink) = failing_storage();
    fixture.context.limits.max_artifact_bytes = 1024;
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        fixture.call(
            "bash",
            json!({"command":"while :; do printf abcdefgh01234567; done"}),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(sink.attempted.load(Ordering::SeqCst));
    assert_failed_storage(&result, &"abcdefgh01234567".repeat(8));
    assert_eq!(result.structured_content["output_limit"], true);
    assert_eq!(result.structured_content["cleanup_failed"], false);
    assert_eq!(result.structured_content["captured_bytes"], 1024);
    assert_reaped(fixture.observer.processes.lock().unwrap()[0].pid);
}

#[tokio::test]
async fn failed_output_storage_stays_uncertain_for_user_shells() {
    let (fixture, sink) = failing_storage();
    let error = fixture
        .tools
        .user_shell(
            "printf '%0256d' 0".into(),
            &fixture.context,
            Cancellation::new(),
        )
        .await
        .unwrap_err();
    assert!(sink.attempted.load(Ordering::SeqCst));
    assert!(matches!(error, ToolError::Uncertain(_)));
}

#[tokio::test]
async fn failed_output_storage_stays_uncertain_for_a_git_worktree_change() {
    let (mut fixture, sink) = failing_storage();
    let command = concat!(
        "git init -q -b main parent && cd parent && ",
        "git config user.name Fixture && git config user.email fixture@example.invalid && ",
        "git commit -qm initial --allow-empty && git rev-parse HEAD"
    );
    let setup = fixture
        .call("bash", json!({"command": command}))
        .await
        .unwrap();
    assert!(!setup.is_error, "{}", text(&setup));
    assert!(!sink.attempted.load(Ordering::SeqCst));
    let directory = fixture.context.cwd.join("child");
    fixture.context.cwd.push("parent");
    // The branch name alone makes the worktree creation message exceed the display limit.
    let args = quip_tools::GitWorktreeArgs::Create {
        directory: directory.clone(),
        branch: format!("quip/{}", "x".repeat(128)),
        base_commit: text(&setup).trim().to_owned(),
    };
    let error = fixture
        .tools
        .git_worktree(args, &fixture.context, Cancellation::new())
        .await
        .unwrap_err();
    assert!(directory.join(".git").is_file());
    assert!(sink.attempted.load(Ordering::SeqCst));
    assert!(matches!(error, ToolError::Uncertain(_)));
}

#[tokio::test]
async fn tail_boundary_preserves_valid_unicode_and_newest_lossy_output() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_bytes = 128;
    let result = fixture.call("bash", json!({"command":"printf 'head終'; i=0; while [ $i -lt 127 ]; do printf a; i=$((i+1)); done"})).await.unwrap();
    assert_eq!(text(&result), "a".repeat(127));
    assert_eq!(result.structured_content["invalid_utf8"], false);
    assert_eq!(
        fixture
            .artifacts
            .bytes(result.full_output.as_ref().unwrap()),
        format!("head終{}", "a".repeat(127)).as_bytes()
    );
    let result = fixture.call("bash", json!({"command":"i=0; while [ $i -lt 50 ]; do printf '\\377'; i=$((i+1)); done; printf NEWEST"})).await.unwrap();
    assert!(text(&result).ends_with("NEWEST"));
    assert!(text(&result).len() <= 128);
    assert_eq!(result.structured_content["invalid_utf8"], true);
}

#[tokio::test]
async fn redirected_background_work_is_reported_as_interrupted() {
    let fixture = Fixture::new();
    let result = fixture
        .call(
            "bash",
            json!({"command":"/bin/sh -c 'printf \"%s\\n\" \"$$\" > child.pid; while [ ! -e release ]; do sleep 0.01; done; printf bad > forbidden' >/dev/null 2>&1 & while [ ! -s child.pid ]; do sleep 0.01; done; exit 0"}),
        )
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.structured_content["background_interrupted"], true);
    assert_eq!(result.structured_content["outcome_unknown"], false);
    assert_eq!(result.structured_content["output_complete"], true);
    assert!(text(&result).contains("check for partial effects"));
    assert_eq!(result.structured_content["exit_code"], 0);
    release_after_cleanup(&fixture).await;
}

#[tokio::test]
async fn capture_limit_stops_a_flooding_command_and_retains_its_prefix() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_bytes = 128;
    fixture.context.limits.max_artifact_bytes = 1024;
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        fixture.call(
            "bash",
            json!({"command":"while :; do printf 'abcdefgh01234567'; done"}),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result.is_error);
    assert_eq!(result.structured_content["output_limit"], true);
    assert_eq!(result.structured_content["output_complete"], false);
    // Quip stopped the whole group itself, so the outcome is known.
    assert_eq!(result.structured_content["outcome_unknown"], false);
    assert_eq!(
        fixture
            .artifacts
            .bytes(result.full_output.as_ref().unwrap())
            .len(),
        1024
    );
    assert_reaped(fixture.observer.processes.lock().unwrap()[0].pid);
}

#[test]
fn shell_guidance_covers_zsh_globs_and_owned_background_jobs() {
    let shell = NativeTools::new()
        .definitions()
        .into_iter()
        .find(|tool| tool.name == "bash")
        .unwrap();
    for hint in [
        "$SHELL",
        "zsh",
        "Run scoped rg (text) or rg --files (paths) in foreground with timeout=10 seconds",
        "If slow or empty, narrow or change the query",
        "Use scoped grep/find only if rg is missing",
        "rg --files -g '*.yml' src",
        "echo '===LOG==='",
        "Reserve background=true for independent long jobs",
        "Final checks foreground",
        "kind=timer",
        "monitor",
        "every_seconds",
        "report_each=true",
        "'! '",
    ] {
        assert!(shell.description.contains(hint), "missing {hint}");
    }
    assert_eq!(
        shell.parameters["properties"]["report_each"]["type"],
        "boolean"
    );
}

// The shell's exit must start cleanup even if its child holds both pipes.
const INHERITED_PIPES: &str = r#"/bin/sh -c 'echo $$ > child.pid; sleep 15; echo bad > forbidden' &
while [ ! -s child.pid ]; do sleep 0.01; done
echo final-out; echo final-err >&2; exit 0"#;

#[tokio::test]
async fn shell_exit_stops_inherited_pipe_holders_without_waiting_for_a_deadline() {
    for guarded in [false, true] {
        let mut fixture = Fixture::new();
        let mut args = json!({"command": INHERITED_PIPES});
        if guarded {
            fixture.tools = NativeTools::new().with_shell_guard();
            args["timeout"] = json!(60);
        }
        let result = tokio::time::timeout(Duration::from_secs(8), fixture.call("bash", args))
            .await
            .expect("cleanup waited for an inherited writer")
            .unwrap();
        assert!(result.is_error);
        let details = &result.structured_content;
        assert_eq!(details["timed_out"], false);
        assert_eq!(details["shell_exited_before_stop"], true);
        assert_eq!(details["background_interrupted"], true);
        assert_eq!(details["outcome_unknown"], false);
        assert_eq!(details["output_complete"], true);
        assert_eq!(details["exit_code"], 0);
        for expected in ["final-out", "final-err", "background=true"] {
            assert!(text(&result).contains(expected));
        }
        release_after_cleanup(&fixture).await;
    }
}

#[tokio::test]
async fn timeout_stops_the_guarded_commands_own_new_session() {
    let mut fixture = Fixture::new();
    fixture.tools = NativeTools::new().with_shell_guard();
    // Like a terminal driver, exec in the direct child and open a new
    // session. The child PID still reserves this new group number.
    let command = r#"exec perl -MPOSIX -e '
        my $sid = POSIX::setsid(); defined($sid) && $sid == $$ or die;
        my $child = fork(); defined $child or die;
        if (!$child) { open(my $f, ">", "child.pid") or die; print $f $$; close($f); }
        sleep 10;
    '"#;
    let result = fixture
        .call("bash", json!({"command":command, "timeout":1}))
        .await
        .unwrap();
    let details = &result.structured_content;
    assert!(result.is_error);
    assert_eq!(details["timed_out"], true);
    assert_eq!(details["cleanup_failed"], false);
    assert_eq!(details["output_complete"], true);
    assert_eq!(details["outcome_unknown"], false);
    let child = fs::read_to_string(fixture.root.path().join("child.pid"))
        .unwrap()
        .parse()
        .unwrap();
    let command = fixture.observer.processes.lock().unwrap()[0].clone();
    assert_ne!(command.process_group, Some(command.pid));
    assert!(!descendant_can_run(child, command.pid));
    assert_reaped(command.pid);
}

#[tokio::test]
async fn output_limit_with_verified_cleanup_is_known() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_bytes = 128;
    fixture.context.limits.max_artifact_bytes = 1024;
    // A background descendant floods the pipe and outlives the leader's wait
    // only if the group stop misses it.
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        fixture.call(
            "bash",
            json!({"command":"/bin/sh -c 'printf \"%s\\n\" \"$$\" > child.pid; while :; do printf abcdefgh01234567; done' & wait"}),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result.is_error);
    assert_eq!(result.structured_content["output_limit"], true);
    assert_eq!(result.structured_content["cleanup_failed"], false);
    assert_eq!(result.structured_content["outcome_unknown"], false);
    assert!(
        text(&result)
            .contains("Command reached its output capture limit and its process group was stopped")
    );
    let process = fixture.observer.processes.lock().unwrap()[0].clone();
    assert_reaped(process.pid);
    let child = fs::read_to_string(fixture.root.path().join("child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while descendant_can_run(child, process.process_group.unwrap()) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the flooding descendant must be stopped");
}

// This process owns a new session, with neither the command's PID nor
// its process group. Release it through a private file, never by a PID
// read from the workspace. A failed test has a bounded fallback.
const ESCAPED_WRITER: &str = r#"perl -MPOSIX -e '
    my $sid = POSIX::setsid(); defined($sid) && $sid == $$ or die;
    open(my $f, ">", "escaped") or die; print $f "ready"; close($f);
    for (1..600) { last if -e "release"; select(undef, undef, undef, 0.02); }
    open(my $done, ">", "released") or die;
' &
while [ ! -s escaped ]; do sleep 0.01; done
echo observed"#;

async fn release_writer(fixture: &Fixture) {
    fs::write(fixture.root.path().join("release"), b"go").unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        while !fixture.root.path().join("released").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("an unowned process was signalled");
}

#[tokio::test]
async fn an_open_pipe_after_a_verified_model_timeout_is_a_failure_the_model_can_inspect() {
    for timeout in [true, false] {
        let fixture = Fixture::new();
        let args = if timeout {
            json!({"command":format!("{ESCAPED_WRITER}; sleep 30"), "timeout":1.0})
        } else {
            json!({"command":format!("{ESCAPED_WRITER}; exit 0")})
        };
        let result = tokio::time::timeout(Duration::from_secs(8), fixture.call("bash", args)).await;
        release_writer(&fixture).await;
        let result = result
            .expect("a process outside the group held the call open")
            .unwrap();
        assert!(result.is_error);
        assert_eq!(result.structured_content["timed_out"], timeout);
        assert_eq!(result.structured_content["cleanup_failed"], false);
        assert_eq!(result.structured_content["output_complete"], false);
        assert_eq!(result.structured_content["outcome_unknown"], !timeout);
        assert!(text(&result).contains("observed"));
        if timeout {
            assert_eq!(result.structured_content["output_pipe_open"], true);
            assert!(text(&result).contains("Remote work may still be running"));
            assert!(text(&result).contains("read-only status check"));
        } else {
            assert!(text(&result).contains("outside the stopped group"));
        }
    }
}

async fn release_after_cleanup(fixture: &Fixture) {
    let process = fixture.observer.processes.lock().unwrap()[0].clone();
    assert_reaped(process.pid);
    let child = fs::read_to_string(fixture.root.path().join("child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!fixture.root.path().join("forbidden").exists());
    fs::write(fixture.root.path().join("release"), b"go").unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while descendant_can_run(child, process.process_group.unwrap()) {
            assert!(!fixture.root.path().join("forbidden").exists());
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cleaned-up descendant must be non-runnable");
    assert!(!fixture.root.path().join("forbidden").exists());
}

#[tokio::test]
async fn bind_failure_never_releases_the_command() {
    for tools in [NativeTools::new(), NativeTools::new().with_shell_guard()] {
        let fixture = Fixture::new();
        fixture.observer.fail.store(true, Ordering::SeqCst);
        let result = tools
            .execute(
                "bash",
                json!({"command":"printf forbidden > forbidden"}),
                &fixture.context,
                Cancellation::new(),
            )
            .await
            .unwrap();
        assert!(result.is_error);
        assert_eq!(result.structured_content["binding_failed"], true);
        assert_eq!(result.structured_content["cleanup_failed"], false);
        assert_eq!(result.structured_content["output_complete"], true);
        assert_eq!(result.structured_content["outcome_unknown"], false);
        assert!(text(&result).contains("No command was started"));
        assert!(!fixture.root.path().join("forbidden").exists());
        let processes = fixture.observer.processes.lock().unwrap();
        assert_eq!(processes.len(), 1);
        assert_reaped(processes[0].pid);
    }
}

struct HangingObserver {
    sender: std::sync::Mutex<Option<oneshot::Sender<ProcessIdentity>>>,
}

struct CancellingObserver {
    token: Cancellation,
}

impl ProcessObserver for CancellingObserver {
    fn spawned(&self, _identity: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async move {
            self.token.cancel();
            Ok(())
        })
    }
}

#[tokio::test]
async fn observer_cancellation_before_success_prevents_gate_release() {
    let mut fixture = Fixture::new();
    let token = Cancellation::new();
    fixture.context.process_observer = Arc::new(CancellingObserver {
        token: token.clone(),
    });
    let result = fixture
        .tools
        .execute(
            "bash",
            json!({"command":"printf bad > forbidden"}),
            &fixture.context,
            token,
        )
        .await
        .unwrap();
    assert_eq!(result.structured_content["cancelled"], true);
    assert!(!fixture.root.path().join("forbidden").exists());
}

struct KillingObserver {
    reap: bool,
}

impl ProcessObserver for KillingObserver {
    fn spawned(&self, identity: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async move {
            let pid = rustix::process::Pid::from_raw(i32::try_from(identity.pid).unwrap()).unwrap();
            rustix::process::kill_process_group(pid, rustix::process::Signal::KILL).unwrap();
            if self.reap {
                rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::empty()).unwrap();
            } else {
                // Close the read end before the first write while leaving
                // the helper owned by Quip for normal cleanup.
                use rustix::process::{WaitId, WaitIdOptions, waitid};
                waitid(
                    WaitId::Pid(pid),
                    WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
                )
                .unwrap()
                .unwrap();
            }
            Ok(())
        })
    }
}

#[tokio::test]
async fn gate_transfer_failure_after_binding_stays_unknown() {
    let mut fixture = Fixture::new();
    fixture.context.process_observer = Arc::new(KillingObserver { reap: false });
    // A concurrent fork can briefly hold a copy of the reader. Send
    // more than a pipe buffer so the transfer cannot appear successful.
    let command = format!("printf bad > forbidden; #{}", "a".repeat(512 * 1024));
    let result = fixture
        .call("bash", json!({"command": command}))
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.structured_content["binding_failed"], true);
    assert_eq!(result.structured_content["cleanup_failed"], false);
    assert_eq!(result.structured_content["outcome_unknown"], true);
    assert!(!text(&result).contains("No command was started"));
    assert!(!fixture.root.path().join("forbidden").exists());
}

#[tokio::test]
async fn externally_reaped_process_loses_its_signaling_authority() {
    let mut fixture = Fixture::new();
    fixture.context.process_observer = Arc::new(KillingObserver { reap: true });
    let result = fixture
        .call("bash", json!({"command":"printf bad > forbidden"}))
        .await;
    assert!(matches!(result, Err(ToolError::Uncertain(_))));
    assert!(!fixture.root.path().join("forbidden").exists());
}

impl ProcessObserver for HangingObserver {
    fn spawned(&self, identity: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async move {
            self.sender
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(identity)
                .unwrap();
            std::future::pending().await
        })
    }
}

#[tokio::test]
async fn cancellation_during_binding_stops_and_reaps_without_running_command() {
    let mut fixture = Fixture::new();
    let (sender, receiver) = oneshot::channel();
    fixture.context.process_observer = Arc::new(HangingObserver {
        sender: std::sync::Mutex::new(Some(sender)),
    });
    let cancel = Cancellation::new();
    let execution_cancel = cancel.clone();
    let context = fixture.context.clone();
    let task = tokio::spawn(async move {
        NativeTools::new()
            .execute(
                "bash",
                json!({"command":"printf bad > forbidden"}),
                &context,
                execution_cancel,
            )
            .await
    });
    let process = tokio::time::timeout(Duration::from_secs(2), receiver)
        .await
        .unwrap()
        .unwrap();
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(result.structured_content["cancelled"], true);
    assert!(!fixture.root.path().join("forbidden").exists());
    assert_reaped(process.pid);
}

#[tokio::test]
async fn dropping_future_during_binding_kills_and_reaps_immediately() {
    let mut fixture = Fixture::new();
    let (sender, receiver) = oneshot::channel();
    fixture.context.process_observer = Arc::new(HangingObserver {
        sender: std::sync::Mutex::new(Some(sender)),
    });
    let context = fixture.context.clone();
    let task = tokio::spawn(async move {
        NativeTools::new()
            .execute(
                "bash",
                json!({"command":"printf bad > forbidden"}),
                &context,
                Cancellation::new(),
            )
            .await
    });
    let process = tokio::time::timeout(Duration::from_secs(2), receiver)
        .await
        .unwrap()
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(!fixture.root.path().join("forbidden").exists());
    assert_reaped(process.pid);
}

#[tokio::test]
async fn deadline_bounds_a_stalled_process_observer() {
    let mut fixture = Fixture::new();
    let (sender, receiver) = oneshot::channel();
    fixture.context.process_observer = Arc::new(HangingObserver {
        sender: std::sync::Mutex::new(Some(sender)),
    });
    let context = fixture.context.clone();
    let task = tokio::spawn(async move {
        NativeTools::new()
            .execute(
                "bash",
                json!({"command":"printf bad > forbidden", "timeout":0.08}),
                &context,
                Cancellation::new(),
            )
            .await
    });
    let process = tokio::time::timeout(Duration::from_secs(2), receiver)
        .await
        .unwrap()
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(result.structured_content["timed_out"], false);
    assert_eq!(result.structured_content["setup_timed_out"], true);
    assert_eq!(result.structured_content["outcome_unknown"], false);
    assert!(text(&result).contains("No command was started"));
    assert!(!fixture.root.path().join("forbidden").exists());
    assert_reaped(process.pid);
}

#[tokio::test]
async fn dropping_active_future_stops_descendant_mutation() {
    let fixture = Fixture::new();
    let (task, _abort, child, process) = gated_descendant(&fixture).await;
    assert!(!fixture.root.path().join("forbidden").exists());
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_reaped(process.pid);
    // A surviving descendant can mutate only after this release. The old test
    // used sleep before mutation, so scheduling delay could miss the abort window.
    fs::write(fixture.root.path().join("release"), b"go").unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while descendant_can_run(child, process.process_group.unwrap()) {
            assert!(!fixture.root.path().join("forbidden").exists());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("owned descendant must stop after abort");
    assert!(!fixture.root.path().join("forbidden").exists());
}

#[tokio::test]
async fn descendant_barrier_releases_live_work_in_positive_control() {
    let fixture = Fixture::new();
    let (task, _abort, _child, process) = gated_descendant(&fixture).await;
    assert!(!fixture.root.path().join("forbidden").exists());
    fs::write(fixture.root.path().join("release"), b"go").unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!result.is_error, "{}", text(&result));
    assert_eq!(
        fs::read(fixture.root.path().join("forbidden")).unwrap(),
        b"bad"
    );
    assert_reaped(process.pid);
}

struct AbortExecution(tokio::task::AbortHandle);

impl Drop for AbortExecution {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct StoppingObserver {
    sender: std::sync::Mutex<Option<oneshot::Sender<ProcessIdentity>>>,
}

impl ProcessObserver for StoppingObserver {
    fn spawned(&self, identity: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async move {
            let pid = rustix::process::Pid::from_raw(i32::try_from(identity.pid).unwrap()).unwrap();
            rustix::process::kill_process(pid, rustix::process::Signal::STOP)
                .map_err(std::io::Error::from)?;
            loop {
                if rustix::process::waitid(
                    rustix::process::WaitId::Pid(pid),
                    rustix::process::WaitIdOptions::STOPPED
                        | rustix::process::WaitIdOptions::NOHANG
                        | rustix::process::WaitIdOptions::NOWAIT,
                )
                .map_err(std::io::Error::from)?
                .is_some()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
            self.sender
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(identity)
                .unwrap();
            Ok(())
        })
    }
}

#[tokio::test]
async fn cancelling_or_dropping_a_blocked_large_gate_transfer_cannot_grant_execution() {
    for drop_future in [false, true] {
        let mut fixture = Fixture::new();
        let (sender, receiver) = oneshot::channel();
        fixture.context.process_observer = Arc::new(StoppingObserver {
            sender: std::sync::Mutex::new(Some(sender)),
        });
        let context = fixture.context.clone();
        let command = format!("printf bad > forbidden; #{}", "a".repeat(512 * 1024));
        let cancellation = Cancellation::new();
        let token = cancellation.clone();
        let task = tokio::spawn(async move {
            NativeTools::new()
                .execute("bash", json!({"command":command}), &context, token)
                .await
        });
        let _abort = AbortExecution(task.abort_handle());
        let process = tokio::time::timeout(Duration::from_secs(2), receiver)
            .await
            .unwrap()
            .unwrap();
        // The helper is confirmed stopped, so the frame cannot drain through
        // its pipe. Let the sender reach its blocked write before cancellation.
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        if drop_future {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        } else {
            cancellation.cancel();
            let result = tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(result.structured_content["cancelled"], true);
        }
        assert_reaped(process.pid);
        assert!(!fixture.root.path().join("forbidden").exists());
    }
}

#[tokio::test]
async fn interrupted_pid_publication_does_not_imply_a_live_descendant() {
    let fixture = Fixture::new();
    let context = fixture.context.clone();
    let task = tokio::spawn(async move {
        NativeTools::new().execute("bash", json!({"command":"/bin/sh -c 'exec 3>child.1; printf ready > publication-open; while [ ! -e publish ]; do sleep 0.01; done; printf \"%s\\n\" \"$$\" >&3; while [ ! -e release ]; do sleep 0.01; done; printf bad > forbidden.1' & wait"}), &context, Cancellation::new()).await
    });
    let _abort = AbortExecution(task.abort_handle());
    tokio::time::timeout(Duration::from_secs(2), async {
        while !fixture.root.path().join("publication-open").exists() {
            assert!(!task.is_finished());
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let process = fixture.observer.processes.lock().unwrap()[0].clone();
    assert!(group_has_runnable_descendant(process.pid));
    assert!(
        fs::read(fixture.root.path().join("child.1"))
            .unwrap()
            .is_empty()
    );
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_reaped(process.pid);
    fs::write(fixture.root.path().join("publish"), b"go").unwrap();
    fs::write(fixture.root.path().join("release"), b"go").unwrap();
    assert_fork_descendants_stopped(&fixture, process.pid).await;
    assert!(
        fs::read(fixture.root.path().join("child.1"))
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn concurrent_forks_cannot_survive_dropped_execution_to_mutate_after_release() {
    // A small fixed batch exercises Darwin's snapshot-based killpg traversal.
    // Every descendant gates its mutation, so none can race ahead of abort.
    for _round in 0..8 {
        let fixture = Fixture::new();
        let context = fixture.context.clone();
        let task = tokio::spawn(async move {
            NativeTools::new().execute("bash", json!({"command":"/bin/sh -c 'printf \"%s\\n\" \"$$\" > child.0; while [ ! -e release ]; do sleep 0.01; done; printf bad > forbidden.0' & while [ ! -s child.0 ]; do sleep 0.01; done; printf ready > forking; i=1; while [ $i -lt 16 ]; do /bin/sh -c 'printf \"%s\\n\" \"$$\" > child.$1; while [ ! -e release ]; do sleep 0.01; done; printf bad > forbidden.$1' quip \"$i\" & i=$((i+1)); done; wait"}), &context, Cancellation::new()).await
        });
        let _abort = AbortExecution(task.abort_handle());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !fixture.root.path().join("forking").exists() {
                assert!(!task.is_finished());
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let process = fixture.observer.processes.lock().unwrap()[0].clone();
        let first_child = fs::read_to_string(fixture.root.path().join("child.0"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(descendant_can_run(first_child, process.pid));
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_reaped(process.pid);
        fs::write(fixture.root.path().join("release"), b"go").unwrap();
        assert_fork_descendants_stopped(&fixture, process.pid).await;
    }
}

async fn assert_fork_descendants_stopped(fixture: &Fixture, group: u32) {
    let mut group_live_or_unresolved = Vec::new();
    let mut published_live_or_unresolved = Vec::new();
    let mut incomplete_pid_files = Vec::new();
    let stopped = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            group_live_or_unresolved = runnable_group_descendants(group);
            published_live_or_unresolved.clear();
            incomplete_pid_files.clear();
            for entry in fs::read_dir(fixture.root.path()).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name();
                let name = name.to_str().unwrap();
                assert!(
                    !name.starts_with("forbidden."),
                    "a fork survived cleanup and mutated after release"
                );
                if name.starts_with("child.") {
                    if let Ok(pid) = fs::read_to_string(entry.path()).unwrap().trim().parse() {
                        if descendant_can_run(pid, group) {
                            published_live_or_unresolved.push(pid);
                        }
                    } else {
                        // Redirection creates the file before printf publishes
                        // the PID. Cancellation can leave it empty permanently;
                        // the independent group scan still checks unpublished children.
                        incomplete_pid_files.push(name.to_owned());
                    }
                }
            }
            if group_live_or_unresolved.is_empty() && published_live_or_unresolved.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        stopped.is_ok(),
        "forked descendants must stop after cancellation: group={group}, \
         group_live_or_unresolved={group_live_or_unresolved:?}, \
         published_live_or_unresolved={published_live_or_unresolved:?}, \
         incomplete_pid_files={incomplete_pid_files:?}"
    );
    assert!(fs::read_dir(fixture.root.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("forbidden.")
    }));
}

fn group_has_runnable_descendant(group: u32) -> bool {
    !runnable_group_descendants(group).is_empty()
}

fn runnable_group_descendants(group: u32) -> Vec<u32> {
    #[cfg(target_os = "macos")]
    {
        use libproc::processes::{ProcFilter, pids_by_type};
        // libproc 0.15 can mistake stale errno for an error on an empty
        // filtered result. All is nonempty; getpgid below filters independently.
        pids_by_type(ProcFilter::All)
            .unwrap()
            .into_iter()
            .filter(|pid| *pid != 0 && *pid != group)
            .filter(|pid| descendant_can_run(*pid, group))
            .collect()
    }
    #[cfg(target_os = "linux")]
    {
        fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<u32>().ok())
            })
            .filter(|pid| *pid != group && *pid != 0)
            .filter(|pid| descendant_can_run(*pid, group))
            .collect()
    }
}

async fn gated_descendant(
    fixture: &Fixture,
) -> (
    tokio::task::JoinHandle<Result<quip_tools::ToolResult, ToolError>>,
    AbortExecution,
    u32,
    ProcessIdentity,
) {
    let context = fixture.context.clone();
    let task = tokio::spawn(async move {
        NativeTools::new().execute("bash", json!({"command":"/bin/sh -c 'printf \"%s\\n\" \"$$\" > child.pid; while [ ! -e release ]; do sleep 0.01; done; printf bad > forbidden' & wait"}), &context, Cancellation::new()).await
    });
    let abort = AbortExecution(task.abort_handle());
    let child = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(pid) = fs::read_to_string(fixture.root.path().join("child.pid"))
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert!(
                !task.is_finished(),
                "shell exited before descendant reached its barrier"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("descendant must reach the release barrier");
    let process = fixture.observer.processes.lock().unwrap()[0].clone();
    assert_ne!(child, process.pid);
    assert!(
        descendant_can_run(child, process.pid),
        "barrier must belong to a live member of the recorded process group"
    );
    (task, abort, child, process)
}

fn descendant_can_run(pid: u32, group: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        let pid = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
        match rustix::process::getpgid(Some(pid)) {
            Err(rustix::io::Errno::SRCH) => return false,
            Ok(actual) if actual.as_raw_nonzero().get() as u32 != group => return false,
            Ok(_) => {}
            Err(error) => panic!("cannot verify descendant process group: {error}"),
        }
        libproc::proc_pid::pidinfo::<libproc::bsd_info::BSDInfo>(pid.as_raw_nonzero().get(), 0)
            .map(|info| info.pbi_status != 5) // Darwin SZOMB cannot execute.
            .unwrap_or(true)
    }
    #[cfg(target_os = "linux")]
    {
        match fs::read(format!("/proc/{pid}/stat")) {
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) =>
            {
                false
            }
            Err(error) => panic!("cannot verify descendant state: {error}"),
            Ok(stat) => {
                let boundary = stat.iter().rposition(|byte| *byte == b')').unwrap();
                let mut fields = std::str::from_utf8(&stat[boundary + 1..])
                    .unwrap()
                    .split_ascii_whitespace();
                let state = fields.next().unwrap();
                let actual_group: i64 = fields.nth(1).unwrap().parse().unwrap();
                let threads: u64 = fields.nth(14).unwrap().parse().unwrap();
                // An exiting task can temporarily report -1. Retry the scan
                // instead of treating an unknown group as proven absence.
                actual_group < 0
                    || (actual_group == i64::from(group)
                        && (threads > 1 || !matches!(state, "Z" | "X")))
            }
        }
    }
}

#[tokio::test]
async fn a_shell_accepts_long_timeouts_and_waits_by_default() {
    let fixture = Fixture::new();
    for arguments in [
        json!({"command":"printf finished","timeout":180}),
        json!({"command":"printf finished"}),
    ] {
        let result = fixture.call("bash", arguments).await.unwrap();
        assert_eq!(text(&result), "finished");
        assert!(!result.is_error);
    }
}

#[tokio::test]
async fn a_slow_foreground_search_times_out_and_a_narrow_retry_finds_the_match() {
    let mut fixture = Fixture::new();
    let jobs = TestJobs::new(Duration::from_secs(30), false);
    fixture.context.jobs = Some(jobs.clone());
    fs::write(fixture.root.path().join("source.txt"), "other\nneedle\n").unwrap();
    // A FIFO with no writer stalls the broad search without a large fixture.
    let _gate = fifo(&fixture);
    let search = "search=rg; command -v rg >/dev/null || search=grep";
    let broad = format!("{search}; cat gate source.txt | $search needle");
    let result = tokio::time::timeout(
        Duration::from_secs(8),
        fixture.call("bash", json!({"command": broad, "timeout": 1})),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result.is_error, "{}", text(&result));
    assert_eq!(result.structured_content["timed_out"], true);
    assert_eq!(result.structured_content["outcome_unknown"], false);
    assert_reaped(fixture.observer.processes.lock().unwrap()[0].pid);

    let narrow = format!("{search}; $search needle source.txt");
    let retry = fixture
        .call("bash", json!({"command": narrow, "timeout": 10}))
        .await
        .unwrap();
    assert!(!retry.is_error, "{}", text(&retry));
    assert_eq!(text(&retry), "needle\n");
    assert_eq!(jobs.offered.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn timeout_validation_and_precancellation_do_not_spawn() {
    let fixture = Fixture::new();
    for timeout in [
        json!(-1.0),
        json!(0.0),
        json!(1e-20),
        json!(1e80),
        json!("bad"),
    ] {
        assert!(matches!(
            fixture
                .call("bash", json!({"command":"true", "timeout":timeout}))
                .await,
            Err(ToolError::Refused(reason)) if reason.contains("No command was started")
        ));
    }
    let cancellation = Cancellation::new();
    cancellation.cancel();
    assert!(matches!(
        fixture
            .tools
            .execute(
                "bash",
                json!({"command":"true"}),
                &fixture.context,
                cancellation
            )
            .await,
        Err(ToolError::Refused(reason)) if reason.contains("cancelled") && reason.contains("No command was started")
    ));
    assert!(fixture.observer.processes.lock().unwrap().is_empty());
    assert!(fs::read_dir(fixture.root.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn missing_directory_or_failed_helper_is_a_refusal_before_dispatch() {
    let mut fixture = Fixture::new();
    let root = fixture.context.cwd.clone();
    let input = || json!({"command":"printf bad > forbidden"});
    fixture.context.cwd = root.join("missing");
    assert!(matches!(fixture.call("bash", input()).await,
        Err(ToolError::Refused(reason)) if reason.contains("working directory") && reason.contains("No command was started")));
    fixture.context.cwd = root.clone();
    let helper = root.join("not-executable");
    fs::write(&helper, []).unwrap();
    fixture.context.exec_helper = helper;
    for tools in [NativeTools::new(), NativeTools::new().with_shell_guard()] {
        assert!(
            matches!(tools.execute("bash", input(), &fixture.context, Cancellation::new()).await,
            Err(ToolError::Refused(reason)) if reason.contains("No command was started"))
        );
    }
    assert!(fixture.observer.processes.lock().unwrap().is_empty());
    assert!(!root.join("forbidden").exists());
}

#[tokio::test]
async fn guarded_user_shell_binds_its_separate_group_and_reports_the_real_exit() {
    let fixture = Fixture::new();
    let result = fixture
        .tools
        .user_shell(
            "printf '%s' \"$$\"; exit 7".into(),
            &fixture.context,
            Cancellation::new(),
        )
        .await
        .unwrap();
    let identity = fixture.observer.processes.lock().unwrap()[0].clone();
    assert_eq!(text(&result), identity.pid.to_string());
    assert_ne!(identity.process_group, Some(identity.pid));
    assert_eq!(result.structured_content["exit_code"], 7);
    assert_eq!(result.structured_content["outcome_unknown"], false);
    assert_reaped(identity.pid);
    let leader = rustix::process::Pid::from_raw(identity.process_group.unwrap() as i32).unwrap();
    assert_eq!(
        rustix::process::test_kill_process(leader),
        Err(rustix::io::Errno::SRCH)
    );
}

#[tokio::test]
async fn guarded_background_cleanup_and_bind_failure_preserve_ownership() {
    let fixture = Fixture::new();
    let result = fixture.tools.user_shell(
        r#"/bin/sh -c 'echo $$ > child.pid; while [ ! -e release ]; do sleep 0.01; done; echo bad > forbidden' >/dev/null 2>&1 & while [ ! -s child.pid ]; do sleep 0.01; done; exit 0"#.into(),
        &fixture.context, Cancellation::new()
    ).await.unwrap();
    assert_eq!(result.structured_content["background_interrupted"], true);
    assert_eq!(result.structured_content["exit_code"], 0);
    release_after_cleanup(&fixture).await;
    fixture.observer.fail.store(true, Ordering::SeqCst);
    let result = fixture
        .tools
        .user_shell(
            "echo bad > ungated".into(),
            &fixture.context,
            Cancellation::new(),
        )
        .await
        .unwrap();
    assert_eq!(result.structured_content["binding_failed"], true);
    assert_eq!(result.structured_content["outcome_unknown"], true);
    assert!(!fixture.root.path().join("ungated").exists());
}

#[tokio::test]
async fn shell_display_counts_every_output_line_beyond_the_displayed_tail() {
    let mut fixture = Fixture::new();
    fixture.context.limits.max_inline_lines = 3;
    // Separate pipes may deliver stderr before stdout. Keep the
    // unterminated line last in the byte stream whose lines we count.
    let result = fixture
        .call(
            "bash",
            json!({"command": "seq 1 100; printf 'no newline'; exit 4"}),
        )
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.structured_content["exit_code"], 4);
    assert_eq!(result.structured_content["display_truncated"], true);
    assert_eq!(result.structured_content["display"], json!({"lines": 101}));
    assert!(
        result.structured_content["wall_time_seconds"]
            .as_f64()
            .unwrap()
            >= 0.0
    );
    let silent = fixture
        .call("bash", json!({"command": "true"}))
        .await
        .unwrap();
    assert_eq!(silent.structured_content["display"], json!({"lines": 0}));
}

/// Records what a call's command printed, for a job host that waits for it.
#[derive(Default)]
struct Printed(std::sync::Mutex<Vec<u8>>);

impl ProcessObserver for Printed {
    fn spawned(&self, _: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async { Ok(()) })
    }

    fn output(&self, bytes: &[u8]) {
        self.0.lock().unwrap().extend_from_slice(bytes);
    }
}

/// Wants every call back once it may detach, and keeps or gives back what
/// it is offered.
struct TestJobs {
    after: Duration,
    refuse: bool,
    full: usize,
    /// Wanted only once the call printed this, as captured output.
    printed: Option<(Arc<Printed>, &'static str)>,
    offered: std::sync::atomic::AtomicUsize,
    adopted: std::sync::Mutex<Vec<quip_tools::BackgroundJob>>,
    spool_before_grant: Option<std::path::PathBuf>,
    spooled: std::sync::Mutex<Option<quip_tools::SpooledJob>>,
}

impl TestJobs {
    fn new(after: Duration, refuse: bool) -> Arc<Self> {
        Self::waiting(after, refuse, None)
    }

    fn waiting(
        after: Duration,
        refuse: bool,
        printed: Option<(Arc<Printed>, &'static str)>,
    ) -> Arc<Self> {
        Arc::new(Self {
            after,
            refuse,
            full: 0,
            printed,
            offered: Default::default(),
            adopted: Default::default(),
            spool_before_grant: None,
            spooled: Default::default(),
        })
    }

    /// Wants the call of `fixture` back once it may detach and it printed
    /// `text`. A call detaches at a fixed time after it began, which on a
    /// busy machine can pass before its command has printed anything.
    fn once_printed(fixture: &mut Fixture, after: Duration, text: &'static str) -> Arc<Self> {
        let printed = Arc::new(Printed::default());
        fixture.context.process_observer = printed.clone();
        let jobs = Self::waiting(after, false, Some((printed, text)));
        fixture.context.jobs = Some(jobs.clone());
        jobs
    }

    fn take(&self) -> quip_tools::BackgroundJob {
        self.adopted.lock().unwrap().pop().expect("an adopted job")
    }
}

impl quip_tools::JobHost for TestJobs {
    fn allows_background_request(&self) -> bool {
        true
    }

    fn allows_monitor(&self) -> bool {
        true
    }

    fn detach_after(&self) -> Duration {
        self.after
    }

    fn wanted(&self) -> quip_tools::JobFuture<'_, ()> {
        Box::pin(async {
            // The observer hears output only once it is captured, so the
            // call detaches with it in its output so far.
            if let Some((printed, text)) = &self.printed {
                while !String::from_utf8_lossy(&printed.0.lock().unwrap()).contains(text) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        })
    }

    fn adopt(
        &self,
        job: quip_tools::BackgroundJob,
    ) -> quip_tools::JobFuture<'_, Result<String, quip_tools::BackgroundJob>> {
        Box::pin(async move {
            if self.offered.fetch_add(1, Ordering::SeqCst) < self.full {
                // The vacancy arrives before the pump has polled its
                // receiver. Another chat can win the slot the first time.
                let (vacancy, slot) = tokio::sync::watch::channel(());
                vacancy.send_replace(());
                return Err(job.wait_for_slot(slot));
            }
            if self.refuse {
                return Err(job);
            }
            let mut job = job;
            job.keep_on_restart();
            if let Some(path) = &self.spool_before_grant {
                let job = job.spool(path).map_err(|(_, error)| error).unwrap();
                assert!(fs::read(path).unwrap().is_empty());
                *self.spooled.lock().unwrap() = Some(job);
            } else {
                self.adopted.lock().unwrap().push(job);
            }
            Ok("job-1".into())
        })
    }
}

#[tokio::test]
async fn private_command_round_trips_only_through_the_guarded_pipes() {
    // Cross the ordinary inline limit and offer immediate detachment.
    // Neither the capture nor its consumer should use those output paths.
    let (mut fixture, sink) = failing_storage();
    let preview = Arc::new(Printed::default());
    fixture.context.process_observer = preview.clone();
    let jobs = TestJobs::new(Duration::ZERO, false);
    fixture.context.jobs = Some(jobs.clone());

    let mut captured = [0; 259];
    let n = quip_tools::private_command(
        r"if read -r line; then exit 1; fi; printf ignored >&2; printf '%0256d\r\n' 0",
        &fixture.context,
        Cancellation::new(),
        None,
        &mut captured,
    )
    .await
    .unwrap();
    assert_eq!(n, 258);
    assert_eq!(&captured[..256], &[b'0'; 256]);
    assert_eq!(&captured[256..n], b"\r\n");

    // The gate must leave all stdin bytes after the grant for the child.
    let mut output = [0; 259];
    let used = quip_tools::private_command(
        "printf ignored >&2; exec /bin/cat",
        &fixture.context,
        Cancellation::new(),
        Some(&captured[..n]),
        &mut output,
    )
    .await
    .unwrap();
    assert_eq!(&output[..used], &captured[..n]);
    assert!(preview.0.lock().unwrap().is_empty());
    assert!(!sink.attempted.load(Ordering::SeqCst));
    assert_eq!(jobs.offered.load(Ordering::SeqCst), 0);
    assert!(fs::read_dir(fixture.root.path()).unwrap().next().is_none());
}

#[tokio::test]
async fn private_command_refuses_both_grants_if_the_observer_fails() {
    for input in [None, Some(b"fixture input".as_slice())] {
        let fixture = Fixture::new();
        fixture.observer.fail.store(true, Ordering::SeqCst);
        let mut output = [1; 32];
        let error = quip_tools::private_command(
            "printf forbidden > forbidden",
            &fixture.context,
            Cancellation::new(),
            input,
            &mut output,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ToolError::Refused(_)));
        assert_eq!(output, [0; 32]);
        let processes = fixture.observer.processes.lock().unwrap();
        assert_eq!(processes.len(), 1);
        assert_reaped(processes[0].pid);
        assert!(!fixture.root.path().join("forbidden").exists());
    }
}

struct GrantCheck {
    bound: Arc<common::RecordingObserver>,
    entered: tokio::sync::Notify,
    disconnected: Cancellation,
}

impl ProcessObserver for GrantCheck {
    fn spawned(&self, process: ProcessIdentity) -> ObserverFuture<'_> {
        self.bound.spawned(process)
    }

    fn before_private_grant(&self) -> ObserverFuture<'_> {
        Box::pin(async move {
            self.entered.notify_one();
            self.disconnected.cancelled().await;
            Err(ToolError::Uncertain("observer-marker".into()))
        })
    }

    fn output(&self, _: &[u8]) {
        panic!("a private command must not publish a preview")
    }
}

#[tokio::test]
async fn private_command_stops_on_disconnect_or_cancellation_after_binding() {
    for input in [None, Some(b"input-marker".as_slice())] {
        for cancel in [false, true] {
            let (mut fixture, sink) = failing_storage();
            let check = Arc::new(GrantCheck {
                bound: fixture.observer.clone(),
                entered: Default::default(),
                disconnected: Cancellation::new(),
            });
            fixture.context.process_observer = check.clone();
            let stop = Cancellation::new();
            let mut output = [1; 64];
            let error = tokio::time::timeout(Duration::from_secs(10), async {
                let run = quip_tools::private_command(
                    "printf started > forbidden; printf output-marker; exec /bin/cat",
                    &fixture.context,
                    stop.clone(),
                    input,
                    &mut output,
                );
                tokio::pin!(run);
                tokio::select! {
                    () = check.entered.notified() => {}
                    _ = &mut run => panic!("the private command skipped the final check"),
                }
                assert_eq!(check.bound.processes.lock().unwrap().len(), 1);
                if cancel {
                    stop.cancel();
                } else {
                    check.disconnected.cancel();
                }
                run.await.unwrap_err()
            })
            .await
            .unwrap();
            if cancel {
                assert!(matches!(error, ToolError::Cancelled));
            } else {
                assert!(matches!(error, ToolError::Refused(_)));
            }
            assert!(!format!("{error:?}").contains("marker"));
            assert_eq!(output, [0; 64]);
            assert!(!sink.attempted.load(Ordering::SeqCst));
            assert_reaped(check.bound.processes.lock().unwrap()[0].pid);
            assert!(!fixture.context.cwd.join("forbidden").exists());
        }
    }
}

#[tokio::test]
async fn private_command_check_does_not_run_for_an_ordinary_guarded_shell() {
    let mut fixture = Fixture::new();
    fixture.tools = NativeTools::new().with_shell_guard();
    let check = Arc::new(GrantCheck {
        bound: fixture.observer.clone(),
        entered: Default::default(),
        disconnected: Cancellation::new(),
    });
    check.disconnected.cancel();
    fixture.context.process_observer = check.clone();
    let result = fixture
        .call("bash", json!({"command":"true"}))
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(check.bound.processes.lock().unwrap().len(), 1);
    tokio::select! {
        biased;
        () = check.entered.notified() => panic!("ordinary shell asked for a private grant"),
        () = std::future::ready(()) => {}
    }
}

#[tokio::test]
async fn private_command_withholds_both_streams_after_a_failed_exit() {
    let (mut fixture, sink) = failing_storage();
    let preview = Arc::new(Printed::default());
    fixture.context.process_observer = preview.clone();
    let mut output = [1; 512];
    let error = quip_tools::private_command(
        "printf diagnostic-marker >&2; /bin/cat; exit 7",
        &fixture.context,
        Cancellation::new(),
        Some(&b"input-marker".repeat(32)),
        &mut output,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, ToolError::Uncertain(_)));
    assert!(!format!("{error:?}").contains("marker"));
    assert_eq!(output, [0; 512]);
    assert!(preview.0.lock().unwrap().is_empty());
    assert!(!sink.attempted.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_pipe_job_tail_keeps_raw_bytes_bounded_without_consuming_the_output() {
    let mut fixture = Fixture::new();
    let jobs = TestJobs::once_printed(&mut fixture, Duration::from_millis(10), "ready\n");
    let command = r#"printf 'ready\n'
        while [ ! -e more ]; do sleep 0.02; done
        printf '%09000d' 0
        printf '\377last\n' >&2
        while [ ! -e release ]; do sleep 0.02; done
        printf 'done\n'"#;
    let result = fixture
        .call("bash", json!({"command": command, "timeout": 30}))
        .await
        .unwrap();
    assert_eq!(result.structured_content["status"], "detached");
    let path = fixture.root.path().join("occupied");
    fs::write(&path, b"held").unwrap();
    let (mut job, error) = jobs.take().spool(&path).err().unwrap();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    let snapshot = job.watch_tail();
    assert_eq!(snapshot(), (b"ready\n".to_vec(), false));
    let finish = tokio::spawn(job.finish(Cancellation::new(), Cancellation::new()));
    fs::write(fixture.root.path().join("more"), b"").unwrap();
    let mut output = b"ready\n".to_vec();
    output.extend(std::iter::repeat_n(b'0', 9000));
    output.extend_from_slice(b"\xfflast\n");
    tokio::time::timeout(Duration::from_secs(10), async {
        while !snapshot().0.ends_with(b"\xfflast\n") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("live output while the command is still waiting");
    assert!(!finish.is_finished());
    assert_eq!(snapshot(), (output[output.len() - 8192..].to_vec(), true));
    fs::write(fixture.root.path().join("release"), b"").unwrap();
    let end = tokio::time::timeout(Duration::from_secs(10), finish)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(end.exit_code, Some(0));
    output.extend_from_slice(b"done\n");
    assert_eq!(snapshot(), (output[output.len() - 8192..].to_vec(), true));
    assert_eq!(fixture.artifacts.bytes(&end.output.unwrap()), output);
    assert_eq!(fs::read(&path).unwrap(), b"held");
}

/// A spooled job's output goes to a file through a spooler. A job watched
/// to its end reports its exit code and the end of all it wrote, standard
/// error included; a released one keeps writing with no owner.
#[tokio::test(flavor = "multi_thread")]
async fn a_spooled_job_reports_its_end_and_keeps_writing_when_released() {
    use quip_tools::process::{Liveness, kill_group, liveness};
    let mut fixture = Fixture::new();
    fixture.tools = NativeTools::new().with_shell_guard();
    let jobs = TestJobs::once_printed(&mut fixture, Duration::from_millis(100), "started\n");
    let gate = fifo(&fixture);
    let command = format!(
        "printf 'started\\n'; read line < '{}'; printf 'oops\\n' >&2; printf 'done\\n'; exit 3",
        gate.display()
    );
    let result = fixture
        .call("bash", json!({"command": command}))
        .await
        .unwrap();
    assert_eq!(result.structured_content["output_so_far"], "started\n");
    let path = fixture.root.path().join("watched.out");
    let job = jobs
        .take()
        .spool(&path)
        .map_err(|(_, error)| error)
        .unwrap();
    assert_eq!(job.spool_path(), path);
    let pid = job.identity().pid;
    let end = tokio::spawn(job.finish(Cancellation::new(), Cancellation::new()));
    tokio::task::spawn_blocking(move || fs::write(gate, "go\n"))
        .await
        .unwrap()
        .unwrap();
    let end = tokio::time::timeout(Duration::from_secs(10), end)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(end.exit_code, Some(3));
    assert!(!end.timed_out && !end.killed);
    assert_eq!(end.tail, "started\noops\ndone\n");
    assert_eq!(end.output, None);
    assert!(end.notes.is_empty(), "{:?}", end.notes);
    assert_reaped(pid);
    // A spool exists once; the watcher of the job removes it.
    let again = fixture
        .call("bash", json!({"command": "sleep 1"}))
        .await
        .unwrap();
    assert_eq!(again.structured_content["status"], "detached");
    let (job, error) = jobs.take().spool(&path).err().unwrap();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&path).unwrap(), b"started\noops\ndone\n");
    let end = job
        .finish(Cancellation::new(), Cancellation::new())
        .await
        .unwrap();
    assert_eq!(end.exit_code, Some(0));

    let command = "while :; do echo tick; sleep 0.02; done";
    fixture
        .call("bash", json!({"command": command}))
        .await
        .unwrap();
    let path = fixture.root.path().join("released.out");
    let job = jobs
        .take()
        .spool(&path)
        .map_err(|(_, error)| error)
        .unwrap();
    let identity = job.identity().clone();
    assert_ne!(identity.process_group, Some(identity.pid));
    assert!(quip_tools::is_tool_process(Some(identity.pid as i32)));
    let release = Cancellation::new();
    let watched = tokio::spawn(job.finish(Cancellation::new(), release.clone()));
    release.cancel();
    assert_eq!(watched.await.unwrap(), None);
    let spool = quip_tools::Spool::open(&path).unwrap();
    let before = spool.len().unwrap();
    // Each pass of the loop sleeps 20 ms, which a busy host, or one that
    // runs the test at background priority, stretches to 100 ms or more.
    // Wait for the output rather than for a set time.
    tokio::time::timeout(Duration::from_secs(10), async {
        while spool.len().unwrap() <= before + 20 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the released job keeps writing to its spool");
    assert_eq!(liveness(&identity), Liveness::Running);
    assert!(!spool.complete().unwrap());
    assert!(kill_group(&identity).unwrap());
    wait_until_reaped(identity.pid).await;
    // The spooler, which the group's stop spares, ends with the output.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !spool.complete().unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

/// The spooler keeps at most its limit and reads its input to the end, so
/// the command that writes never meets a closed pipe.
#[test]
fn the_spooler_keeps_its_limit_and_reads_to_the_end() {
    use std::io::Write;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("job.out");
    let spool = fs::File::create(&path).unwrap();
    let mut spooler = std::process::Command::new(env!("CARGO_BIN_EXE_quip-tools-exec-helper"))
        .args([quip_tools::JOB_SPOOL_COMMAND, "10"])
        .stdin(std::process::Stdio::piped())
        .stdout(spool)
        .spawn()
        .unwrap();
    let mut input = spooler.stdin.take().unwrap();
    for _ in 0..64 {
        input.write_all(&[b'x'; 1024]).unwrap();
    }
    drop(input);
    assert!(spooler.wait().unwrap().success());
    assert_eq!(fs::read(&path).unwrap(), b"xxxxxxxxxx");
}

#[test]
fn the_spooler_reports_a_failed_write_after_draining_the_pipe() {
    use std::io::Write;
    use std::process::Stdio;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("job.out");
    fs::write(&path, "prefix").unwrap();
    // A read-only output descriptor fails the first write on both platforms.
    let mut spooler = std::process::Command::new(env!("CARGO_BIN_EXE_quip-tools-exec-helper"))
        .args([quip_tools::JOB_SPOOL_COMMAND, "1024"])
        .stdin(Stdio::piped())
        .stdout(fs::File::open(&path).unwrap())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = spooler.stdin.take().unwrap();
    for _ in 0..256 {
        input.write_all(&[b'x'; 8192]).unwrap();
    }
    drop(input);
    assert!(!spooler.wait().unwrap().success());
    assert_eq!(fs::read(path).unwrap(), b"prefix");
}

/// Let both the shell and the spooler finish before starting the monitor.
/// The final report must retain the limit warning even on a clean exit.
#[tokio::test(flavor = "multi_thread")]
async fn a_fast_job_that_fills_its_capture_warns_and_keeps_the_prefix() {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};

    for spooled in [true, false] {
        let mut fixture = Fixture::new();
        fixture.context.limits.max_artifact_bytes = 128;
        fixture.context.limits.max_inline_bytes = 128;
        let jobs = TestJobs::once_printed(&mut fixture, Duration::from_millis(10), "start");
        let gate = fifo(&fixture);
        let command = "printf start; read line < gate; printf '%0256d' 0";
        let result = fixture
            .call("bash", json!({"command": command}))
            .await
            .unwrap();
        assert_eq!(result.structured_content["status"], "detached");
        let job = jobs.take();
        let pid = job.identity().pid;
        let path = fixture.root.path().join("fast.out");
        let ready = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::task::spawn_blocking(move || fs::write(gate, "go\n"))
                .await
                .unwrap()
                .unwrap();
            let shell = Pid::from_raw(pid as i32).unwrap();
            let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
            while waitid(WaitId::Pid(shell), options).unwrap().is_none()
                || spooled && !quip_tools::Spool::open(&path).unwrap().complete().unwrap()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let end = if spooled {
            let job = job.spool(&path).map_err(|(_, error)| error).unwrap();
            ready.await.unwrap();
            job.finish(Cancellation::new(), Cancellation::new()).await
        } else {
            ready.await.unwrap();
            job.finish(Cancellation::new(), Cancellation::new()).await
        }
        .unwrap();
        assert_reaped(pid);
        assert_eq!(end.exit_code, Some(0));
        assert!(!end.killed && !end.timed_out);
        let prefix = format!("start{}", "0".repeat(123));
        assert_eq!(end.tail, prefix);
        assert_eq!(
            fixture.artifacts.bytes(end.output.as_ref().unwrap()),
            prefix.as_bytes()
        );
        assert_eq!(
            end.notes
                .iter()
                .filter(|note| note.contains("capture limit"))
                .count(),
            1,
            "{:?}",
            end.notes
        );
    }
}

fn fifo(fixture: &Fixture) -> std::path::PathBuf {
    let path = fixture.root.path().join("gate");
    let status = std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spooled_job_does_not_wait_for_inherited_output_writers() {
    for escaped in [false, true] {
        let mut fixture = Fixture::new();
        fixture.tools = NativeTools::new().with_shell_guard();
        let host = TestJobs::new(Duration::ZERO, false);
        fixture.context.jobs = Some(host.clone());
        let script = if escaped {
            ESCAPED_WRITER
        } else {
            INHERITED_PIPES
        };
        let command = format!("while [ ! -e go ]; do sleep 0.01; done; {script}");
        let result = fixture
            .call("bash", json!({"command":command,"background":true}))
            .await
            .unwrap();
        assert_eq!(result.structured_content["status"], "detached");
        let path = fixture.root.path().join("spooled.out");
        let job = host.take().spool(&path).map_err(|(_, err)| err).unwrap();
        fs::write(fixture.root.path().join("go"), b"go").unwrap();
        let end = tokio::time::timeout(
            Duration::from_secs(8),
            job.finish(Cancellation::new(), Cancellation::new()),
        )
        .await;
        let closed = quip_tools::Spool::open(&path).unwrap().complete().unwrap();
        if escaped {
            release_writer(&fixture).await;
        } else {
            release_after_cleanup(&fixture).await;
        }
        let end = end.expect("a writer held the spooler open").unwrap();
        assert!(closed);
        assert_eq!(end.exit_code, Some(0));
        assert!(!end.timed_out && !end.killed);
        let (output, note) = if escaped {
            ("observed", "outside the stopped group")
        } else {
            ("final-err", "Background work remained")
        };
        assert!(end.tail.contains(output), "{end:?}");
        assert!(end.notes.iter().any(|n| n.contains(note)), "{end:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_call_detaches_and_its_job_reports_the_exit() {
    let mut fixture = Fixture::new();
    let jobs = TestJobs::once_printed(&mut fixture, Duration::from_millis(100), "started\n");
    let gate = fifo(&fixture);
    let command = format!(
        "printf 'started\\n'; read line < '{}'; printf 'done\\n'; exit 3",
        gate.display()
    );
    let result = fixture
        .call("bash", json!({"command": command}))
        .await
        .unwrap();
    assert!(!result.is_error, "{}", text(&result));
    let details = &result.structured_content;
    assert_eq!(details["status"], "detached");
    assert_eq!(details["job"], "job-1");
    assert_eq!(details["outcome_unknown"], false);
    assert_eq!(details["output_so_far"], "started\n");
    assert_eq!(details["note"], quip_types::JOB_DETACHED_NOTE);
    let pid = details["pid"].as_u64().unwrap() as u32;
    assert!(text(&result).contains("\"status\": \"detached\""));

    let job = jobs.take();
    assert_eq!(job.identity().pid, pid);
    assert!(quip_tools::is_tool_process(Some(pid as i32)));
    assert_eq!(job.command(), command);
    assert_eq!(job.timeout(), None);
    assert_eq!(job.remaining(), None);
    let end = tokio::spawn(job.finish(Cancellation::new(), Cancellation::new()));
    tokio::task::spawn_blocking(move || fs::write(gate, "go\n"))
        .await
        .unwrap()
        .unwrap();
    let end = tokio::time::timeout(Duration::from_secs(10), end)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(end.exit_code, Some(3));
    assert!(!end.timed_out && !end.killed);
    assert_eq!(end.tail, "started\ndone\n");
    assert_eq!(end.output, None);
    assert!(end.notes.is_empty(), "{:?}", end.notes);
    assert_reaped(pid);
}

#[tokio::test]
async fn an_explicit_request_survives_competing_claims_on_a_full_job_table() {
    let mut fixture = Fixture::new();
    let mut jobs = TestJobs::new(Duration::from_secs(60), false);
    Arc::get_mut(&mut jobs).unwrap().full = 2;
    fixture.context.jobs = Some(jobs.clone());
    let command = "echo started; while [ ! -e release ]; do sleep 0.01; done; echo done";
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        fixture.call(
            "bash",
            json!({
                "command": command, "background": true, "timeout": 30
            }),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.structured_content["status"], "detached");
    assert_eq!(jobs.offered.load(Ordering::SeqCst), 3);
    let job = jobs.take();
    assert_eq!(job.timeout(), Some(Duration::from_secs(30)));
    let end = tokio::spawn(job.finish(Cancellation::new(), Cancellation::new()));
    fs::write(fixture.root.path().join("release"), b"go").unwrap();
    let end = end.await.unwrap().unwrap();
    assert_eq!(end.exit_code, Some(0));
    assert_eq!(end.tail, "started\ndone\n");
}

#[tokio::test]
async fn background_request_without_capacity_waits_for_the_original_process_once() {
    for supported in [false, true] {
        let mut fixture = Fixture::new();
        let jobs = TestJobs::new(Duration::from_secs(60), true);
        if supported {
            fixture.context.jobs = Some(jobs.clone());
        }
        let result = fixture
            .call(
                "bash",
                json!({"command":"echo marker >> starts; sleep 0.1; echo done", "background":true}),
            )
            .await
            .unwrap();
        assert_eq!(result.structured_content["exit_code"], 0);
        assert_eq!(result.structured_content["outcome_unknown"], false);
        assert_eq!(jobs.offered.load(Ordering::SeqCst), usize::from(supported));
        assert_eq!(
            fs::read_to_string(fixture.root.path().join("starts")).unwrap(),
            "marker\n"
        );
        assert_eq!(text(&result), "done\n");
    }
}

#[tokio::test]
async fn invalid_background_flag_never_starts_a_shell() {
    let fixture = Fixture::new();
    let result = fixture
        .call(
            "bash",
            json!({"command":"touch forbidden", "background":"yes"}),
        )
        .await;
    assert!(matches!(result, Err(ToolError::Refused(_))));
    assert!(fixture.observer.processes.lock().unwrap().is_empty());
    assert!(!fixture.root.path().join("forbidden").exists());
}

#[tokio::test]
async fn invalid_or_unsupported_monitors_never_start_a_shell() {
    let mut fixture = Fixture::new();
    let command = "touch forbidden";
    let unsupported = json!({"command":command,"monitor":"queue"});
    assert!(matches!(
        fixture.call("bash", unsupported).await,
        Err(ToolError::Refused(_))
    ));
    let host = TestJobs::new(Duration::ZERO, false);
    fixture.context.jobs = Some(host.clone());
    for mut args in [
        json!({"every_seconds":60}),
        json!({"report_each":true}),
        json!({"monitor":"x","report_each":"true"}),
        json!({"monitor":""}),
        json!({"monitor":"   "}),
        json!({"monitor":"a\nb"}),
        json!({"monitor":"é".repeat(61)}),
        json!({"monitor":"x","timeout":0}),
        json!({"monitor":"x","timeout":1.5}),
        json!({"monitor":"x","timeout":1801}),
        json!({"monitor":"x","every_seconds":0}),
        json!({"monitor":"x","every_seconds":-1}),
        json!({"monitor":"x","every_seconds":1.5}),
        json!({"monitor":"x","every_seconds":301}),
        json!({"monitor":"x","every_seconds":5,"timeout":4}),
        json!({"monitor":"x","background":false}),
    ] {
        args["command"] = command.into();
        let result = fixture.call("bash", args).await;
        assert!(matches!(result, Err(ToolError::Refused(_))));
    }
    assert_eq!(host.offered.load(Ordering::SeqCst), 0);
    assert!(fixture.observer.processes.lock().unwrap().is_empty());
    assert!(!fixture.root.path().join("forbidden").exists());
}

#[tokio::test]
async fn a_declined_monitor_never_grants_the_command_or_waits_for_a_slot() {
    for full in [false, true] {
        let mut fixture = Fixture::new();
        let mut host = TestJobs::new(Duration::from_secs(60), !full);
        Arc::get_mut(&mut host).unwrap().full = usize::from(full);
        fixture.context.jobs = Some(host.clone());
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            fixture.call(
                "bash",
                json!({
                    "command":"touch forbidden", "monitor":"jobs", "every_seconds":1
                }),
            ),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(ToolError::Refused(_))));
        assert_eq!(host.offered.load(Ordering::SeqCst), 1);
        assert!(!fixture.root.path().join("forbidden").exists());
        assert_reaped(fixture.observer.processes.lock().unwrap()[0].pid);
    }
}

#[tokio::test]
async fn a_fast_monitor_detaches_before_the_first_line_and_preserves_its_exit_code() {
    let mut fixture = Fixture::new();
    let host = TestJobs::new(Duration::from_secs(60), false);
    fixture.context.jobs = Some(host.clone());
    let command = "printf 'first\\n'; printf 'second\\n' >&2; exit 3";
    let started = fixture
        .call("bash", json!({"command":command,"monitor":"build"}))
        .await
        .unwrap();
    assert_eq!(started.structured_content["status"], "detached");
    assert_eq!(started.structured_content["output_so_far"], "");
    let job = host.take();
    assert_eq!(job.monitor(), Some("build"));
    assert!(!job.report_each());
    assert_eq!(job.timeout(), Some(Duration::from_secs(300)));
    let pid = job.identity().pid;
    let end = job
        .finish(Cancellation::new(), Cancellation::new())
        .await
        .unwrap();
    assert_eq!(end.exit_code, Some(3));
    assert_eq!(end.tail, "first\nsecond\n");
    assert_reaped(pid);
}

#[tokio::test]
async fn reporting_each_monitor_reading_requires_an_explicit_request() {
    for report_each in [false, true] {
        let mut fixture = Fixture::new();
        let host = TestJobs::new(Duration::from_secs(60), false);
        fixture.context.jobs = Some(host.clone());
        fixture
            .call(
                "bash",
                json!({"command":"printf ready","monitor":"build","report_each":report_each}),
            )
            .await
            .unwrap();
        let job = host.take();
        assert_eq!(job.report_each(), report_each);
        let end = job
            .finish(Cancellation::new(), Cancellation::new())
            .await
            .unwrap();
        assert_eq!(end.exit_code, Some(0));
    }
}

#[test]
fn an_expired_or_ungranted_monitor_frame_cannot_execute() {
    use std::{
        io::Write,
        process::{Command, Stdio},
        time::SystemTime,
    };
    let fixture = Fixture::new();
    for (deadline, tail) in [
        (SystemTime::UNIX_EPOCH, b"G".as_slice()),
        (SystemTime::now() + Duration::from_secs(30), b"".as_slice()),
        (
            SystemTime::now() + Duration::from_secs(30),
            b"GG".as_slice(),
        ),
    ] {
        let payload = serde_json::to_vec(&json!({
            "version":5,
            "check":{"version":3,"shell":b"/bin/sh","command":"touch forbidden"},
            "every_seconds":1,
            "timeout_seconds":1,
            "deadline":deadline
        }))
        .unwrap();
        let mut gate = Command::new(&fixture.context.exec_helper)
            .arg("__exec-gate")
            .current_dir(&fixture.context.cwd)
            .env_clear()
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut input = gate.stdin.take().unwrap();
        input
            .write_all(&(payload.len() as u32).to_be_bytes())
            .unwrap();
        input.write_all(&payload).unwrap();
        input.write_all(tail).unwrap();
        drop(input);
        assert_eq!(
            gate.wait().unwrap().success(),
            deadline == SystemTime::UNIX_EPOCH
        );
        assert!(!fixture.root.path().join("forbidden").exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_monitor_stops_if_a_check_leaves_a_worker_running() {
    for redirect in ["", ">/dev/null 2>&1"] {
        let mut fixture = Fixture::new();
        let path = fixture.root.path().join("monitor.out");
        let mut host = TestJobs::new(Duration::ZERO, false);
        Arc::get_mut(&mut host).unwrap().spool_before_grant = Some(path);
        fixture.context.jobs = Some(host.clone());
        let _gate = fifo(&fixture);
        // A redirected worker can outlive the shell without holding a
        // writer on the spool. Both kinds must prevent the next sample.
        let command = format!(
            "if [ -e child.pid ]; then touch repeated; exit 0; fi; \
             /bin/sh -c 'read line < gate' {redirect} & echo $! > child.pid"
        );
        fixture
            .call(
                "bash",
                json!({
                    "command":command, "monitor":"workers", "timeout":30, "every_seconds":1
                }),
            )
            .await
            .unwrap();
        let job = host.spooled.lock().unwrap().take().unwrap();
        let identity = job.identity().clone();
        let end = tokio::time::timeout(
            Duration::from_secs(10),
            job.finish(Cancellation::new(), Cancellation::new()),
        )
        .await
        .expect("the gate must stop after the first check")
        .unwrap();
        assert!(end.exit_code.is_some_and(|code| code != 0), "{end:?}");
        let captured = fixture.artifacts.bytes(end.output.as_ref().unwrap());
        assert!(
            String::from_utf8_lossy(&captured).contains("left a process running"),
            "{end:?}"
        );
        assert!(!fixture.root.path().join("repeated").exists());
        assert_ne!(identity.process_group, Some(identity.pid));
        release_after_cleanup(&fixture).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_monitor_preserves_a_short_unfinished_line_without_replaying_it() {
    let mut fixture = Fixture::new();
    let path = fixture.root.path().join("monitor.out");
    let mut host = TestJobs::new(Duration::ZERO, false);
    Arc::get_mut(&mut host).unwrap().spool_before_grant = Some(path.clone());
    fixture.context.jobs = Some(host.clone());
    let _gate = fifo(&fixture);
    fixture
        .call(
            "bash",
            json!({
                "command":"printf sample; read line < gate", "monitor":"counts", "timeout":30
            }),
        )
        .await
        .unwrap();
    let job = host.spooled.lock().unwrap().take().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while fs::read(&path).unwrap() != b"sample" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("partial line in the spool");
    let stop = Cancellation::new();
    stop.cancel();
    let end = job.finish(stop, Cancellation::new()).await.unwrap();
    assert!(end.killed && end.tail.is_empty());
    assert_eq!(
        fixture.artifacts.bytes(end.output.as_ref().unwrap()),
        b"sample"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn losing_the_owner_stops_a_monitor_during_and_between_checks() {
    use quip_tools::process::{Liveness, kill_group, liveness};
    for (command, interval, expected) in [
        ("echo ready; read line < gate", None, "ready\n"),
        ("echo ready; read line < gate", Some(60), "ready\n"),
        ("echo ready", Some(60), "ready\n\n"),
    ] {
        let mut fixture = Fixture::new();
        let _gate = fifo(&fixture);
        let path = fixture.root.path().join("monitor.out");
        let mut host = TestJobs::new(Duration::ZERO, false);
        Arc::get_mut(&mut host).unwrap().spool_before_grant = Some(path.clone());
        fixture.context.jobs = Some(host.clone());
        let mut arguments = json!({"command":command, "monitor":"readings", "timeout":180});
        if let Some(seconds) = interval {
            arguments["every_seconds"] = seconds.into();
        }
        fixture.call("bash", arguments).await.unwrap();
        let job = host.spooled.lock().unwrap().take().unwrap();
        let identity = job.identity().clone();
        let spool = quip_tools::Spool::open(&path).unwrap();
        // A second newline comes only from the gate after it reaped the
        // shell. The other two cases hold the streaming or recurring shell.
        tokio::time::timeout(Duration::from_secs(10), async {
            while !fs::read_to_string(&path).unwrap().starts_with(expected) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("first check started");
        assert_eq!(liveness(&identity), Liveness::Running);
        assert!(!spool.complete().unwrap());
        // The host tried keep_on_restart. Closing the guard's lifeline
        // still has to stop a monitor even if no new daemon takes over.
        job.release();
        let stopped = tokio::time::timeout(Duration::from_secs(10), async {
            while liveness(&identity) != Liveness::Exited || !spool.complete().unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        if stopped.is_err() {
            // Do not strand a blocked fixture if the guard regresses.
            let _ = kill_group(&identity);
        }
        wait_until_reaped(identity.pid).await;
        stopped.expect("the monitor and its output writers stopped with the owner");
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recurring_monitor_delimits_each_check_and_stops_with_its_group() {
    let mut fixture = Fixture::new();
    let path = fixture.root.path().join("monitor.out");
    let mut host = TestJobs::new(Duration::from_secs(60), false);
    Arc::get_mut(&mut host).unwrap().spool_before_grant = Some(path.clone());
    fixture.context.jobs = Some(host.clone());
    let _gate = fifo(&fixture);
    let command = "if [ ! -e first ]; then : > first; printf one; exit 3; fi; printf 'two\\n'; read line < gate";
    let result = fixture
        .call(
            "bash",
            json!({
                "command":command, "monitor":"requests", "timeout":1800, "every_seconds":1
            }),
        )
        .await
        .unwrap();
    assert_eq!(result.structured_content["status"], "detached");
    let job = host.spooled.lock().unwrap().take().unwrap();
    let identity = job.identity().clone();
    let kill = Cancellation::new();
    let end = tokio::spawn(job.finish(kill.clone(), Cancellation::new()));
    let observations = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if fs::read_to_string(&path).unwrap().ends_with("two\n") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    kill.cancel();
    let end = end.await.unwrap().unwrap();
    observations.expect("second monitor check");
    assert!(end.killed && !end.timed_out);
    assert!(end.tail.is_empty());
    let captured = fixture.artifacts.bytes(end.output.as_ref().unwrap());
    assert!(
        captured.starts_with(b"one\nMonitor check failed ("),
        "{end:?}"
    );
    assert!(captured.ends_with(b"two\n"), "{end:?}");
    assert_eq!(
        quip_tools::process::liveness(&identity),
        quip_tools::process::Liveness::Exited
    );
    assert_reaped(identity.pid);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_detach_finishes_in_the_foreground() {
    let mut fixture = Fixture::new();
    let jobs = TestJobs::new(Duration::from_millis(50), true);
    fixture.context.jobs = Some(jobs.clone());
    let result = fixture
        .call("bash", json!({"command": "sleep 0.4; printf 'hi\\n'"}))
        .await
        .unwrap();
    assert_eq!(jobs.offered.load(Ordering::SeqCst), 1, "offered only once");
    assert_eq!(result.structured_content["exit_code"], 0);
    assert_eq!(result.structured_content["outcome_unknown"], false);
    assert_eq!(text(&result), "hi\n");

    // The user's own shell never detaches.
    let user = fixture
        .tools
        .user_shell("sleep 0.3".into(), &fixture.context, Cancellation::new())
        .await
        .unwrap();
    assert_eq!(user.structured_content["exit_code"], 0);
    assert_eq!(jobs.offered.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_keeps_its_timeout_and_can_be_killed_or_released() {
    let mut fixture = Fixture::new();
    let jobs = TestJobs::new(Duration::from_millis(50), false);
    fixture.context.jobs = Some(jobs.clone());

    // The call's timeout still stops the job: a known end.
    let result = fixture
        .call(
            "bash",
            json!({"command": "printf 'x%.0s' $(seq 1 3000); sleep 30", "timeout": 1}),
        )
        .await
        .unwrap();
    assert_eq!(result.structured_content["status"], "detached");
    let end = jobs
        .take()
        .finish(Cancellation::new(), Cancellation::new())
        .await
        .unwrap();
    assert!(end.timed_out && !end.killed);
    assert_eq!(end.exit_code, Some(128 + 9));
    assert_eq!(end.tail.len(), 2048);
    let full = fixture.artifacts.bytes(end.output.as_ref().unwrap());
    assert_eq!(full.len(), 3000);

    // Killing it stops its whole process group.
    fixture
        .call("bash", json!({"command": "sleep 30 & sleep 30"}))
        .await
        .unwrap();
    let job = jobs.take();
    let identity = job.identity().clone();
    let kill = Cancellation::new();
    let end = tokio::spawn(job.finish(kill.clone(), Cancellation::new()));
    kill.cancel();
    let end = end.await.unwrap().unwrap();
    assert!(end.killed && !end.timed_out);
    assert_eq!(
        quip_tools::process::liveness(&identity),
        quip_tools::process::Liveness::Exited
    );
    assert_reaped(identity.pid);

    // A released job keeps running without an owner.
    fixture
        .call("bash", json!({"command": "exec sleep 30"}))
        .await
        .unwrap();
    let job = jobs.take();
    let identity = job.identity().clone();
    let release = Cancellation::new();
    let watched = tokio::spawn(job.finish(Cancellation::new(), release.clone()));
    release.cancel();
    assert_eq!(watched.await.unwrap(), None);
    assert_eq!(
        quip_tools::process::liveness(&identity),
        quip_tools::process::Liveness::Running
    );
    assert!(quip_tools::process::kill_group(&identity).unwrap());
    wait_until_reaped(identity.pid).await;
}

#[tokio::test]
async fn only_model_commands_are_marked_and_registered_before_the_gate_opens() {
    struct Check(bool);
    impl ProcessObserver for Check {
        fn spawned(&self, process: ProcessIdentity) -> ObserverFuture<'_> {
            Box::pin(async move {
                assert_eq!(
                    quip_tools::is_tool_process(Some(process.pid as i32)),
                    self.0
                );
                Ok(())
            })
        }
    }

    let mut fixture = Fixture::new();
    let command = r#"printf '%s' "${QUIP_TOOL_PROCESS-unset}""#;
    fixture.context.process_observer = Arc::new(Check(false));
    let user = fixture
        .tools
        .user_shell(command.into(), &fixture.context, Cancellation::new())
        .await
        .unwrap();
    assert_eq!(text(&user), "unset");

    fixture.context.process_observer = Arc::new(Check(true));
    fixture
        .context
        .environment
        .push(("QUIP_TOOL_PROCESS".into(), "forged".into()));
    for tools in [NativeTools::new(), NativeTools::new().with_shell_guard()] {
        let result = tools
            .execute(
                "bash",
                json!({"command": command}),
                &fixture.context,
                Cancellation::new(),
            )
            .await
            .unwrap();
        assert_eq!(text(&result), "1");
    }
}
