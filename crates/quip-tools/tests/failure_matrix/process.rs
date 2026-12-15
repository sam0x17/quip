use quip_test_support::{bounded::DEFAULT, process::PidHolder};
use quip_tools::process::{Liveness, ProcessInspector, SystemInspector};
use quip_types::ProcessIdentity;
use std::time::Instant;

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
