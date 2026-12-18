//! A shell has already started when its job record commits. Only a durable
//! handoff can settle the tool while that same process is still running.

use super::*;
use quip_types::fault::{Action, Errno, FaultPlan};

#[tokio::test]
async fn a_lost_job_acknowledgement_tracks_one_launch_and_reports_one_exit() {
    job_commit_fault("journal.commit.after", true).await;
}

#[tokio::test]
async fn a_rolled_back_job_finishes_once_in_the_foreground() {
    job_commit_fault("journal.commit.before", false).await;
}

async fn job_commit_fault(point: &str, committed: bool) {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let helper = fixture.paths.state.with_file_name("helper");
    write_executable(
        &helper,
        r#"#!/bin/sh
[ "$1" = "__job-spool" ] && exec /bin/cat
[ "$1" = "__exec-gate" ] || exit 64
/bin/cat >/dev/null
echo started >> starts
read go < gate && echo task-finished
"#,
    );
    let gate = fixture.cwd.join("gate");
    assert!(
        std::process::Command::new("/usr/bin/mkfifo")
            .arg(&gate)
            .status()
            .unwrap()
            .success()
    );
    let mut gate = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(gate)
        .unwrap();
    let config = ExecutionConfig::qwen(&endpoint, "fixture-qwen", helper, 65_536, 4096).unwrap();
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let session = fixture.session(&mut client).await;
    let start = ClientAction::StartTurn(Box::new(prompt(&session, 0)));
    let run = receipt_run(&command(ask(&mut client, start).await));
    let (mut call, _) = request(&listener).await;
    let fault = FaultPlan::new()
        .at(
            &format!("{point}/agent.record_job"),
            Action::Error(Errno::Eio),
        )
        .scoped(fixture.paths.database())
        .install();
    let args = json!({"command": "build", "background": true, "timeout": 30});
    reply(&mut call, &tool("build", "bash", args)).await;
    if !committed {
        // Keep the shell alive until the attempted handoff has actually failed.
        bounded(async {
            while fault.hits(point) == 0 {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        std::io::Write::write_all(&mut gate, b"go\n").unwrap();
    }
    let (mut call, body) = request(&listener).await;
    assert_eq!(fault.hits(point), 1);
    drop(fault);
    let tools = invocations(&mut client, run.id).await;
    let [tool] = tools.as_slice() else {
        panic!("expected one launch")
    };
    assert_eq!(tool.state, ToolState::Settled);
    let outcome = tool.outcome.as_ref().unwrap();
    assert!(!outcome.is_error, "{outcome:?}");
    let store = quip_store::Store::open_snapshot(fixture.paths.database()).unwrap();
    let jobs = store.running_jobs(Some(session.id)).unwrap();
    if committed {
        let [job] = jobs.as_slice() else {
            panic!("expected one live job")
        };
        assert_eq!(job.run_id, run.id);
        assert_eq!(job.tool_id, tool.id);
        assert_eq!(Some(&job.process), tool.process.as_ref());
        assert_eq!(outcome.structured_content["job"], job.id.to_string());
        assert!(body.to_string().contains(JOB_DETACHED_NOTE));
        agents::say(&mut call, "Running.").await;
        assert_eq!(
            finished_run(&mut client, run.id).await.state,
            RunState::Completed
        );

        std::io::Write::write_all(&mut gate, b"go\n").unwrap();
        let (mut wake, body) = request(&listener).await;
        assert!(body.to_string().contains("task-finished"));
        let ended = store.get_job(job.id).unwrap().unwrap();
        assert_eq!(ended.state, JobState::Exited);
        assert_eq!(ended.exit_code, Some(0));
        let run = agents::active_run(&mut client, session.id).await;
        agents::say(&mut wake, "Finished.").await;
        assert_eq!(
            finished_run(&mut client, run.id).await.state,
            RunState::Completed
        );
    } else {
        assert!(jobs.is_empty());
        assert_eq!(outcome.structured_content["exit_code"], 0);
        assert!(body.to_string().contains("task-finished"));
        agents::say(&mut call, "Finished.").await;
        assert_eq!(
            finished_run(&mut client, run.id).await.state,
            RunState::Completed
        );
    }
    daemon.stop().await;
    assert_eq!(
        store.mailbox_cursor(session.id).unwrap().accepted,
        u64::from(committed)
    );
    assert!(store.running_jobs(None).unwrap().is_empty());
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("starts")).unwrap(),
        "started\n"
    );
}
