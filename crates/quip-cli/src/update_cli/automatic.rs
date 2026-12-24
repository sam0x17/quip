//! The terminal owns the timer. The updater owns the work, including
//! waiting for an idle daemon if the terminal closes while it builds.
use super::{auto_enabled, may_follow_main};
use quip_runtime::{
    RuntimePaths,
    daemon_state::{DaemonTransition, building_update, daemon_transition, queued_update},
    update_queue::{SOURCE_CHECK_INTERVAL, UpdateQueue},
};
use serde::{Deserialize, Serialize};
use std::{process::Stdio, time::Duration};

pub(crate) struct Watch(tokio::task::JoinHandle<()>);

/// Read-only hints for a connecting terminal. The updater rechecks local
/// policy before looking for new code or applying a queued update.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Automatic,
    Building,
    Queued,
    Installing,
    AwaitingActivation,
    Disabled,
    Pinned,
    Unmanaged,
}

pub(crate) fn activity(paths: &RuntimePaths) -> Option<Status> {
    match daemon_transition(paths) {
        DaemonTransition::Updating { .. } => Some(Status::Installing),
        DaemonTransition::AwaitingActivation => Some(Status::AwaitingActivation),
        _ if building_update(paths) => Some(Status::Building),
        _ if queued_update(paths).is_some() => Some(Status::Queued),
        _ => None,
    }
}

pub(crate) fn status(paths: &RuntimePaths) -> Status {
    policy(paths, may_follow_main)
}

fn policy(paths: &RuntimePaths, follows_main: impl FnOnce(&RuntimePaths) -> bool) -> Status {
    let active = activity(paths);
    if let Some(phase) = active.filter(|phase| *phase != Status::Queued) {
        return phase;
    }
    if paths.is_remote() || !paths.config.join("service/owner.json").is_file() {
        Status::Unmanaged
    } else if !auto_enabled(paths) {
        Status::Disabled
    } else if active == Some(Status::Queued) {
        // An existing approval can be activated even on a pinned install.
        Status::Queued
    } else if follows_main(paths) {
        Status::Automatic
    } else {
        Status::Pinned
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Watch {
    pub(crate) fn task(task: impl Future<Output = ()> + Send + 'static) -> Self {
        Self(tokio::spawn(task))
    }

    /// Wait from the end of an attempt. No burst of catch-up checks after
    /// system sleep, a busy filesystem or a long SSH reconnect.
    pub(crate) fn start<F, Fut>(mut delay: Duration, mut check: F) -> Self
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Duration> + Send,
    {
        Self::task(async move {
            loop {
                tokio::time::sleep(delay).await;
                delay = check().await;
            }
        })
    }
}

pub(crate) fn watch(paths: &RuntimePaths) -> Watch {
    let first = check(paths);
    let paths = paths.clone();
    Watch::start(first, move || {
        let paths = paths.clone();
        async move {
            tokio::task::spawn_blocking(move || check(&paths))
                .await
                .unwrap_or(SOURCE_CHECK_INTERVAL)
        }
    })
}

/// One attempt, also used by the short-lived remote connection helper.
/// The child takes the installation's existing observer and source locks,
/// then rechecks the timestamp and policy before contacting the source.
pub(crate) fn check(paths: &RuntimePaths) -> Duration {
    poll(paths, quip_runtime::now_ms(), may_follow_main, |paths| {
        launch(paths);
    })
}

/// An SSH update can advance the timer for this installation. Recheck
/// local provenance first. No remote input goes to the updater.
pub(crate) fn remote_changed(paths: &RuntimePaths) -> bool {
    let follows_main = |paths: &RuntimePaths| {
        super::local_launcher(paths).is_ok_and(|path| {
            matches!(
                crate::source_update::Installation::detect(&path, &paths.config),
                Ok(Some(_))
            )
        })
    };
    early_check(paths, quip_runtime::now_ms(), follows_main, launch)
}

fn early_check(
    paths: &RuntimePaths,
    now: u64,
    follows_main: impl FnOnce(&RuntimePaths) -> bool,
    start: impl FnOnce(&RuntimePaths) -> bool,
) -> bool {
    if policy(paths, follows_main) != Status::Automatic {
        return false;
    }
    let Ok(Some(queue)) = UpdateQueue::open(paths) else {
        return false;
    };
    matches!(queue.request_remote_check(now), Ok(true)) && start(paths)
}

fn poll(
    paths: &RuntimePaths,
    now: u64,
    follows_main: impl FnOnce(&RuntimePaths) -> bool,
    start: impl FnOnce(&RuntimePaths),
) -> Duration {
    if paths.is_remote()
        || !paths.config.join("service/owner.json").is_file()
        || !auto_enabled(paths)
    {
        return SOURCE_CHECK_INTERVAL;
    }
    let Ok(Some(queue)) = UpdateQueue::open(paths) else {
        return SOURCE_CHECK_INTERVAL;
    };
    match queue.has_pending() {
        // A queued approval can be applied without contacting the source.
        Ok(true) => start(paths),
        Ok(false) => {
            let Ok(delay) = queue.next_source_check(now) else {
                return SOURCE_CHECK_INTERVAL;
            };
            if !delay.is_zero() {
                return delay;
            }
            if follows_main(paths) {
                start(paths);
            }
        }
        Err(_) => {}
    }
    SOURCE_CHECK_INTERVAL
}

fn launch(paths: &RuntimePaths) -> bool {
    // The original regular Cargo launcher may have been replaced already.
    let Some(executable) = crate::reopen::running(paths)
        .map(std::path::Path::to_owned)
        .or_else(|| std::env::current_exe().ok())
    else {
        return false;
    };
    let mut command = tokio::process::Command::new(executable);
    command
        .args(["--state-dir"])
        .arg(&paths.state)
        .args(["--config-dir"])
        .arg(&paths.config)
        .args(["update", "--automatic", "--wait"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_runtime::{Settings, SettingsStore};
    use std::{cell::Cell, fs, os::unix::fs::DirBuilderExt};

    #[test]
    fn a_remote_update_requests_one_early_check_only_on_enabled_local_main() {
        let temp = tempfile::tempdir().unwrap();
        let mut paths =
            RuntimePaths::new(temp.path().join("state"), temp.path().join("config")).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&paths.state)
            .unwrap();
        let settings = SettingsStore::open(&paths.config).unwrap();
        let initial = settings.initialize(Settings::default()).unwrap();
        let never = |_: &RuntimePaths| -> bool { panic!("unexpected check") };
        let now = 42;
        assert!(!early_check(&paths, now, never, never));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(paths.config.join("service"))
            .unwrap();
        fs::write(paths.config.join("service/owner.json"), "{}").unwrap();
        let queue = UpdateQueue::open(&paths).unwrap().unwrap();
        drop(queue.begin_source_check(true, now).unwrap().unwrap());
        paths.remote = true;
        assert!(!early_check(&paths, now, never, never));
        paths.remote = false;
        assert!(!early_check(&paths, now, |_| false, never));
        let disabled = settings
            .set(&initial.stamp, "auto_update", Some("false"))
            .unwrap();
        assert!(!early_check(&paths, now, never, never));
        assert!(!queue.source_check_due(now).unwrap());
        settings
            .set(&disabled.stamp, "auto_update", Some("true"))
            .unwrap();
        let start = |local: &RuntimePaths| {
            assert_eq!(local.config, paths.config);
            assert!(queue.begin_source_check(true, now).unwrap().is_some());
            true
        };
        assert!(early_check(&paths, now, |_| true, start));
        assert!(!early_check(&paths, now, |_| true, never));
        assert!(!queue.source_check_due(now).unwrap());
        assert!(!early_check(&paths, now + 30_000, |_| true, |_| false));
        assert!(queue.source_check_due(now + 30_000).unwrap());
    }

    #[test]
    fn open_terminals_share_a_five_minute_check_and_reread_the_setting() {
        let temp = tempfile::tempdir().unwrap();
        let mut paths =
            RuntimePaths::new(temp.path().join("state"), temp.path().join("config")).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&paths.state)
            .unwrap();
        let settings = SettingsStore::open(&paths.config).unwrap();
        let initial = settings.initialize(Settings::default()).unwrap();
        assert!(initial.settings.auto_update);
        let now = 42;
        let started = Cell::new(0);
        let start = |_: &RuntimePaths| started.set(started.get() + 1);
        assert_eq!(policy(&paths, |_| panic!("no service")), Status::Unmanaged);
        poll(&paths, now, |_| panic!("no service"), start);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(paths.config.join("service"))
            .unwrap();
        fs::write(paths.config.join("service/owner.json"), "{}").unwrap();
        paths.remote = true;
        poll(
            &paths,
            now,
            |_| panic!("a tunnel is not a local installation"),
            start,
        );
        paths.remote = false;
        assert_eq!(policy(&paths, |_| false), Status::Pinned);
        assert_eq!(policy(&paths, |_| true), Status::Automatic);
        assert!(
            UpdateQueue::open(&paths)
                .unwrap()
                .unwrap()
                .source_check_due(now)
                .unwrap()
        );
        poll(&paths, now, |_| false, start); // pinned
        assert_eq!(started.get(), 0);
        assert_eq!(poll(&paths, now, |_| true, start), Duration::from_secs(300));
        assert_eq!(started.get(), 1);

        let queue = UpdateQueue::open(&paths).unwrap().unwrap();
        // The child acquired its lock one second after the terminal's tick.
        let last = now + 1000;
        drop(queue.begin_source_check(true, last).unwrap().unwrap());
        assert_eq!(
            poll(&paths, now + 300_000, |_| panic!("too early"), start),
            Duration::from_secs(1)
        );
        assert_eq!(started.get(), 1);
        let next = last + 300_000;
        poll(&paths, next, |_| true, start);
        assert_eq!(started.get(), 2);

        // Existing approvals take priority, even on a pinned install.
        let digest = "a".repeat(64);
        queue
            .stage(None, &digest, |hash| {
                Ok(paths
                    .config
                    .canonicalize()
                    .unwrap()
                    .join("service/bin")
                    .join(hash)
                    .join("quip"))
            })
            .unwrap();
        let disabled = settings
            .set(&initial.stamp, "auto_update", Some("false"))
            .unwrap();
        assert_eq!(policy(&paths, |_| panic!("disabled")), Status::Disabled);
        poll(&paths, next + 1, |_| panic!("disabled"), start);
        assert_eq!(started.get(), 2);
        assert!(queue.has_pending().unwrap());
        settings
            .set(&disabled.stamp, "auto_update", Some("true"))
            .unwrap();
        assert_eq!(policy(&paths, |_| panic!("already queued")), Status::Queued);
        assert!(!early_check(
            &paths,
            next + 2,
            |_| panic!("already queued"),
            |_| panic!("never use a remote notice to activate a queued update"),
        ));
        poll(&paths, next + 2, |_| panic!("already queued"), start);
        assert_eq!(started.get(), 3);
    }

    #[tokio::test]
    async fn a_timer_keeps_checking_until_its_terminal_closes() {
        let (sender, mut checks) = tokio::sync::mpsc::unbounded_channel();
        let watcher = Watch::start(Duration::ZERO, move || {
            sender.send(()).unwrap();
            std::future::ready(Duration::from_millis(1))
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            for _ in 0..3 {
                assert_eq!(checks.recv().await, Some(()));
            }
            drop(watcher);
            while checks.recv().await.is_some() {}
        })
        .await
        .unwrap();
    }
}
