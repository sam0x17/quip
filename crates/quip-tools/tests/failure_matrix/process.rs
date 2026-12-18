#[path = "../common/mod.rs"]
mod common;

use quip_test_support::{
    bounded::{DEFAULT, eventually},
    process::{ChildGuard, PidHolder},
};
use quip_tools::process::{Liveness, ProcessInspector, SystemInspector};
use quip_types::ProcessIdentity;
use std::{
    fs,
    time::{Duration, Instant},
};

#[test]
fn a_recorded_identity_whose_pid_now_names_another_process_is_reused_and_untouched() {
    let root = tempfile::tempdir().unwrap();
    let inspector = SystemInspector::default();
    let first = PidHolder::spawn(root.path().join("first"));
    let earlier = inspector.identity(first.pid()).unwrap().unwrap();
    drop(first);

    // Two Linux processes can start in the same clock tick.
    let deadline = Instant::now() + DEFAULT;
    let (mut holder, current) = loop {
        let holder = PidHolder::spawn(root.path().join("current"));
        let current = inspector.identity(holder.pid()).unwrap().unwrap();
        if current.start_identity != earlier.start_identity {
            break (holder, current);
        }
        assert!(
            Instant::now() < deadline,
            "process start clock did not advance"
        );
    };
    let recorded = ProcessIdentity {
        pid: current.pid,
        ..earlier
    };
    assert_eq!(inspector.liveness(&recorded), Liveness::Reused);
    assert!(holder.alive());
    assert_eq!(
        inspector.identity(holder.pid()).unwrap().as_ref(),
        Some(&current)
    );
    assert_eq!(inspector.liveness(&current), Liveness::Running);
    drop(holder);
    assert_eq!(inspector.liveness(&current), Liveness::Exited);
}

#[test]
fn boot_change_and_unreadable_entries_are_never_reported_running() {
    let inspector = SystemInspector::default();
    let mut recorded = inspector.identity(std::process::id()).unwrap().unwrap();
    recorded.boot_identity = "previous boot".into();
    assert_eq!(inspector.liveness(&recorded), Liveness::Rebooted);
    recorded.boot_identity = inspector.boot_identity().unwrap();
    recorded.pid = 0;
    assert!(matches!(
        inspector.liveness(&recorded),
        Liveness::Unknown(_)
    ));

    #[cfg(target_os = "linux")]
    {
        use std::fs;
        let root = tempfile::tempdir().unwrap();
        let inspector = SystemInspector::with_proc_root(root.path());
        fs::create_dir_all(root.path().join("sys/kernel/random")).unwrap();
        let boot = root.path().join("sys/kernel/random/boot_id");
        fs::write(&boot, "current boot\n").unwrap();
        let entry = root.path().join("42");
        let stat = entry.join("stat");
        fs::create_dir(&entry).unwrap();
        let line = |state| {
            format!("42 (test (holder)) {state} 1 42 42 0 0 0 0 0 0 0 0 0 0 0 0 0 1 0 73 0\n")
        };
        fs::write(&stat, line('S')).unwrap();
        let current = inspector.identity(42).unwrap().unwrap();
        assert_eq!(current.start_identity, "linux-start-ticks:73");
        assert_eq!(current.boot_identity, "current boot");
        assert_eq!(inspector.liveness(&current), Liveness::Running);
        for contents in [line('Z'), line('X'), "not a stat file".into()] {
            fs::write(&stat, contents).unwrap();
            assert!(matches!(inspector.liveness(&current), Liveness::Unknown(_)));
        }
        fs::remove_file(&stat).unwrap();
        assert!(matches!(inspector.liveness(&current), Liveness::Unknown(_)));
        // Reading a directory fails even if the test runs as root.
        fs::create_dir(&stat).unwrap();
        assert!(matches!(inspector.liveness(&current), Liveness::Unknown(_)));
        fs::remove_dir_all(&entry).unwrap();
        assert_eq!(inspector.liveness(&current), Liveness::Exited);
        fs::write(&boot, "another boot").unwrap();
        assert_eq!(inspector.liveness(&current), Liveness::Rebooted);
        fs::remove_file(boot).unwrap();
        assert!(matches!(inspector.liveness(&current), Liveness::Unknown(_)));
    }

    #[cfg(target_os = "macos")]
    if !rustix::process::geteuid().is_root() {
        // launchd belongs to another user.
        recorded.pid = 1;
        assert!(matches!(
            inspector.liveness(&recorded),
            Liveness::Unknown(_)
        ));
    }
}

#[test]
fn a_detached_command_cannot_authorize_killing_another_process_group() {
    let root = tempfile::tempdir().unwrap();
    let mut job = PidHolder::spawn(root.path().join("job"));
    let mut other = PidHolder::spawn(root.path().join("unrelated"));
    let mut recorded = SystemInspector::default()
        .identity(job.pid())
        .unwrap()
        .unwrap();
    recorded.process_group = Some(other.pid());
    assert!(!quip_tools::process::kill_group(&recorded).unwrap());
    assert!(job.alive());
    assert!(other.alive());
}

// Let the test kill the owner after the job handoff, without running any
// daemon destructors. The shell, spooler and guard have their own groups.
quip_test_support::helper!(guarded_job_owner, {
    use quip_tools::{BackgroundJob, JobFuture, JobHost, NativeTools};

    struct Owner;
    impl JobHost for Owner {
        fn detach_after(&self) -> Duration {
            Duration::ZERO
        }

        fn wanted(&self) -> JobFuture<'_, ()> {
            Box::pin(async {})
        }

        fn adopt(&self, mut job: BackgroundJob) -> JobFuture<'_, Result<String, BackgroundJob>> {
            Box::pin(async move {
                job.keep_on_restart();
                let job = job
                    .spool(std::path::Path::new("spool"))
                    .map_err(|(_, error)| error)
                    .unwrap();
                fs::write("identity.tmp", serde_json::to_vec(job.identity()).unwrap()).unwrap();
                fs::rename("identity.tmp", "identity").unwrap();
                tokio::time::sleep(3 * DEFAULT).await;
                panic!("the owner was never killed");
            })
        }
    }

    let mut fixture = common::Fixture::new();
    fixture.context.cwd = std::env::current_dir().unwrap();
    fixture.context.jobs = Some(std::sync::Arc::new(Owner));
    fixture.tools = NativeTools::new().with_shell_guard();
    // Keep all temporary files under the parent's cleanup.
    fixture.root.close().unwrap();
    let command = r#"
        /bin/sh -c 'if test -f redirect; then exec >/dev/null 2>&1; fi; echo $$ > writer.tmp; mv writer.tmp writer; exec sleep 45' &
        for i in {1..600}; do
            if test -e go; then echo continued; exit 0; fi
            sleep 0.05
        done
        exit 1
    "#;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let result = fixture
                .tools
                .execute(
                    "bash",
                    serde_json::json!({"command": command}),
                    &fixture.context,
                    quip_tools::Cancellation::new(),
                )
                .await;
            panic!("the job did not detach: {result:?}");
        });
});

#[test]
fn a_new_leader_reusing_the_group_id_cannot_hold_a_finished_job_open() {
    use quip_tools::process::{identity, job_liveness, kill_group};

    let root = tempfile::tempdir().unwrap();
    let command = PidHolder::spawn(root.path().join("command"));
    let mut recorded = identity(command.pid()).unwrap().unwrap();
    let mut replacement = PidHolder::spawn(root.path().join("replacement"));
    // Keep a second member in the replacement group. Otherwise even an
    // original, empty group could already be declared idle.
    use std::os::unix::process::CommandExt;
    let mut member = ChildGuard::new(
        std::process::Command::new("/bin/cat")
            .stdin(std::process::Stdio::piped())
            .process_group(replacement.pid() as i32)
            .spawn()
            .unwrap(),
    );
    // The finished job dates from before both PIDs were allocated. The
    // replacement really is a group leader, so a membership check alone
    // would retain the workspace until the unrelated command exited.
    recorded.process_group = Some(replacement.pid());
    #[cfg(target_os = "linux")]
    let earlier = "linux-start-ticks:0";
    #[cfg(target_os = "macos")]
    let earlier = "macos-start:0:0";
    recorded.start_identity = earlier.into();
    assert_eq!(job_liveness(&recorded), Liveness::Reused);
    assert!(!kill_group(&recorded).unwrap());
    drop(command);
    assert!(matches!(
        job_liveness(&recorded),
        Liveness::Exited | Liveness::Reused
    ));
    assert!(replacement.alive());
    assert!(member.try_wait().unwrap().is_none());
}

#[tokio::test]
async fn an_owner_crash_preserves_the_job_then_stops_its_inherited_pipe_holder() {
    crash_with_writer(false).await;
}

#[tokio::test]
async fn a_redirected_writer_keeps_the_job_active_until_guard_cleanup() {
    crash_with_writer(true).await;
}

async fn crash_with_writer(redirect: bool) {
    use quip_tools::process::{identity, job_liveness, kill_group, liveness};
    let root = tempfile::tempdir().unwrap();
    let path = |name: &str| root.path().join(name);
    if redirect {
        fs::write(path("redirect"), "").unwrap();
    }
    let mut unrelated = PidHolder::spawn(path("unrelated"));
    let mut owner =
        ChildGuard::spawn(quip_test_support::reexec!(guarded_job_owner).current_dir(root.path()))
            .unwrap();
    eventually("the job and its pipe holder", DEFAULT, || {
        assert!(owner.try_wait().unwrap().is_none());
        path("identity").exists() && path("writer").exists()
    })
    .await;
    let job: ProcessIdentity =
        serde_json::from_slice(&fs::read(path("identity")).unwrap()).unwrap();
    let pid = fs::read_to_string(path("writer"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let writer = identity(pid).unwrap().unwrap();
    let group = job.process_group.unwrap();
    assert_ne!(group, job.pid);
    let anchor = identity(group).unwrap().unwrap();
    let spool = quip_tools::Spool::open(&path("spool")).unwrap();
    assert_eq!(liveness(&job), Liveness::Running);
    assert_eq!(liveness(&writer), Liveness::Running);
    assert!(!spool.complete().unwrap());
    let mut wrong = job.clone();
    wrong.process_group = Some(unrelated.pid());
    assert!(!kill_group(&wrong).unwrap());

    let gone = |process| matches!(liveness(process), Liveness::Exited | Liveness::Reused);
    if redirect {
        // Keep the owner alive but stalled to hold the guard before cleanup.
        // Neither the shell nor the spool now accounts for the live writer.
        fs::write(path("go"), "").unwrap();
        eventually("shell exit and spool EOF", DEFAULT, || {
            gone(&job) && spool.complete().unwrap()
        })
        .await;
        assert_eq!(liveness(&writer), Liveness::Running);
        assert!(matches!(
            job_liveness(&job),
            Liveness::Running | Liveness::Unknown(_)
        ));
        owner.kill();
    } else {
        owner.kill();
        assert_eq!(liveness(&job), Liveness::Running);
        assert_eq!(liveness(&writer), Liveness::Running);
        fs::write(path("go"), "").unwrap();
    }
    eventually("guard cleanup and spool EOF", DEFAULT, || {
        matches!(job_liveness(&job), Liveness::Exited | Liveness::Reused)
            && gone(&writer)
            && gone(&anchor)
            && spool.complete().unwrap()
    })
    .await;
    assert_eq!(fs::read_to_string(path("spool")).unwrap(), "continued\n");
    assert!(unrelated.alive());
}
