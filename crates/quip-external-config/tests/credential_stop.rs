//! [`command::stop_all`] at exit (EP §4.2.5): it kills the credential
//! commands still running and refuses new ones. It acts on the whole
//! process, so this file holds one test and runs as its own binary.
#![cfg(feature = "credentials")]

use quip_external_config::{
    EnvView, Secret,
    command::{self, CommandSpec, CredentialCache, DEFAULT_TTL, FailureKind},
    scrub::Scrubber,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
fn stopping_kills_a_hung_helper_and_refuses_new_runs() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path().canonicalize().unwrap();
    let pid_file = home.join("helper.pid");
    let env = EnvView::from_vars([("HOME", home.clone()), ("PATH", "/usr/bin:/bin".into())]);
    let helper = |text: &str| {
        CommandSpec::claude_helper(
            &Secret::new(text),
            "user settings",
            &env,
            DEFAULT_TTL,
            &Scrubber::default(),
        )
        .unwrap()
    };
    // A helper that never prints, under the real 60-second timeout and three
    // attempts.
    let hung = helper(&format!(
        "sleep 120 & echo $$ > '{}'; wait",
        pid_file.display()
    ));
    let cache = CredentialCache::new();
    let credential = cache.credential(Arc::new(hung));
    let waiting = std::thread::spawn(move || {
        let started = Instant::now();
        (credential.current().map(|_| ()), started.elapsed())
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let pid = loop {
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
        {
            break rustix::process::Pid::from_raw(pid).unwrap();
        }
        assert!(Instant::now() < deadline, "the helper never started");
        std::thread::sleep(Duration::from_millis(10));
    };

    command::stop_all();
    let (outcome, waited) = waiting.join().unwrap();
    let failure = outcome.unwrap_err();
    assert_eq!(failure.kind, FailureKind::Stopped);
    assert_eq!(
        failure.attempts, 1,
        "a stopped refresh runs no more attempts"
    );
    assert!(waited < Duration::from_secs(10), "{waited:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while rustix::process::test_kill_process(pid).is_ok() {
        assert!(Instant::now() < deadline, "the helper survived stop_all");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Nothing starts afterwards.
    let marker = home.join("started");
    let later = helper(&format!("touch '{}'; echo value-123456", marker.display()));
    let failure = command::run(&later).unwrap_err();
    assert_eq!(failure.kind, FailureKind::Stopped);
    assert_eq!(failure.to_string(), "was stopped because Quip is exiting");
    std::thread::sleep(Duration::from_millis(100));
    assert!(!marker.exists());
}
