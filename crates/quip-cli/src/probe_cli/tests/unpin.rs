//! `quip probe --unpin`: consent and retries of a busy daemon.

use super::*;

/// Applies settings as scripted: busy a number of times, then removed.
pub(super) struct Removal {
    pub(super) busy: u32,
    pub(super) applied: Vec<Settings>,
}

impl PinRemoval for Removal {
    async fn apply(
        &mut self,
        _: &SettingsStamp,
        desired: Settings,
    ) -> std::result::Result<Removed, RemovalError> {
        if self.busy > 0 {
            self.busy -= 1;
            return Err(RemovalError::Busy("a turn is running".into()));
        }
        self.applied.push(desired);
        Ok(Removed::Daemon)
    }
}

/// Private state and configuration directories whose settings pin `settings`.
pub(super) fn installed(settings: Settings) -> (tempfile::TempDir, RuntimePaths) {
    let root = tempfile::tempdir().unwrap();
    let paths = RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
    SettingsStore::open(&paths.config)
        .unwrap()
        .initialize(settings)
        .unwrap();
    (root, paths)
}

struct Unpinned {
    result: Result<()>,
    out: Vec<String>,
    applied: Vec<Settings>,
    waited: Duration,
}

async fn unpin_with(
    paths: &RuntimePaths,
    consent: Consent,
    answer: bool,
    busy: u32,
    wait: Duration,
) -> Unpinned {
    unpin_pressed(paths, consent, answer, busy, wait, 0).await
}

/// [`unpin_with`], with Ctrl-C pressed `presses` times as soon as the
/// command listens.
async fn unpin_pressed(
    paths: &RuntimePaths,
    consent: Consent,
    answer: bool,
    busy: u32,
    wait: Duration,
    presses: u32,
) -> Unpinned {
    let mut out = Buffer::default();
    let mut removal = Removal {
        busy,
        applied: Vec::new(),
    };
    let mut clock = FakeClock::default();
    let result = remove_pins(
        paths,
        &mut out,
        consent,
        &mut |_: &str| Ok(answer),
        &mut removal,
        &mut clock,
        wait,
        &mut Presses(presses),
    )
    .await;
    Unpinned {
        result,
        out: out.lines(),
        applied: removal.applied,
        waited: clock.now(),
    }
}

pub(super) fn context_pin(settings: &Settings) -> Option<u32> {
    match &settings.execution {
        ExecutionSettings::ManagedLlamaCpp(managed) => managed.context_tokens,
        _ => panic!("llama.cpp"),
    }
}

/// `quip probe --unpin --yes` retries a busy daemon with backoff within
/// `--wait`, then applies the settings without the pin.
#[tokio::test]
async fn unpin_retries_a_busy_daemon_within_the_wait() {
    let (_root, paths) = installed(llama(Some(32_768)));
    let unpinned = unpin_with(&paths, Consent::Given, false, 2, Duration::from_secs(600)).await;
    unpinned.result.unwrap();
    assert_eq!(unpinned.applied.len(), 1);
    assert_eq!(context_pin(&unpinned.applied[0]), None);
    // Two seconds, then four.
    assert_eq!(unpinned.waited, Duration::from_secs(6));
    assert_eq!(
        unpinned.out,
        [
            "Removes from settings.toml:",
            "  context_tokens = 32768 (an earlier setup's default)",
            "The daemon is busy (a turn is running); retrying until it is idle, for up to 10m.",
            "Removed. The daemon applied the settings; run `quip probe` to measure.",
        ]
    );
}

/// A daemon still busy when the wait ends keeps everything and exits 3.
#[tokio::test]
async fn unpin_gives_up_on_a_daemon_busy_for_the_whole_wait() {
    let (_root, paths) = installed(llama(Some(8_192)));
    let unpinned = unpin_with(
        &paths,
        Consent::Given,
        false,
        u32::MAX,
        Duration::from_secs(90),
    )
    .await;
    assert!(unpinned.applied.is_empty());
    assert_eq!(
        unpinned
            .result
            .unwrap_err()
            .downcast_ref::<ProbeExit>()
            .map(|exit| exit.0),
        Some(3)
    );
    assert_eq!(unpinned.waited, Duration::from_secs(90));
    assert!(
        unpinned.out.last().unwrap().starts_with(
            "The daemon stayed busy (a turn is running), so nothing changed. Run `quip probe \
             --unpin --yes` again"
        ),
        "{:?}",
        unpinned.out
    );
    let saved = SettingsStore::open(&paths.config).unwrap().load().unwrap();
    assert_eq!(context_pin(&saved.settings), Some(8_192));
}

/// Without a terminal or `--yes`, unpin names the pins and the command and
/// changes nothing; a person who answers no changes nothing either.
#[tokio::test]
async fn unpin_without_consent_changes_nothing() {
    let (_root, paths) = installed(llama(Some(32_768)));
    let unpinned = unpin_with(&paths, Consent::Absent, true, 0, Duration::from_secs(600)).await;
    unpinned.result.unwrap();
    assert!(unpinned.applied.is_empty());
    assert_eq!(
        unpinned.out.last().unwrap(),
        "Nothing changed. Run `quip probe --unpin --yes` to remove them without a terminal."
    );
    let declined = unpin_with(&paths, Consent::Ask, false, 0, Duration::from_secs(600)).await;
    declined.result.unwrap();
    assert!(declined.applied.is_empty());
    assert_eq!(declined.out.last().unwrap(), "Nothing changed.");
    let saved = SettingsStore::open(&paths.config).unwrap().load().unwrap();
    assert_eq!(context_pin(&saved.settings), Some(32_768));
}

/// Ctrl-C while `--unpin` waits to retry a busy daemon stops it at once
/// with nothing changed, rather than leaving it to retry for the whole wait.
#[tokio::test]
async fn ctrl_c_stops_the_busy_retry_with_nothing_changed() {
    let (_root, paths) = installed(llama(Some(32_768)));
    let unpinned = unpin_pressed(
        &paths,
        Consent::Given,
        false,
        u32::MAX,
        Duration::from_secs(600),
        1,
    )
    .await;
    assert!(unpinned.applied.is_empty());
    assert_eq!(
        unpinned
            .result
            .unwrap_err()
            .downcast_ref::<ProbeExit>()
            .map(|exit| exit.0),
        Some(130)
    );
    assert_eq!(unpinned.waited, Duration::ZERO);
    assert_eq!(
        unpinned.out[unpinned.out.len() - 2..],
        [
            "The daemon is busy (a turn is running); retrying until it is idle, for up to 10m.",
            "Stopped waiting for the daemon, so nothing changed. Run `quip probe --unpin` again \
             once the current work finishes.",
        ]
    );
    let saved = SettingsStore::open(&paths.config).unwrap().load().unwrap();
    assert_eq!(context_pin(&saved.settings), Some(32_768));
}

/// A running probe keeps `--unpin` waiting as running work does. The
/// settings transaction is not tried, since its stop would cancel the
/// probe, so the daemon is asked only for its lifecycle and the run.
#[tokio::test]
async fn a_running_probe_keeps_the_daemon_busy_without_a_lifecycle_stop() {
    use crate::fake_daemon;
    use quip_types::LifecycleCommand;
    let (_root, paths) = fake_daemon::paths();
    let snapshot = SettingsStore::open(&paths.config)
        .unwrap()
        .initialize(llama(Some(32_768)))
        .unwrap();
    let identity = fake_daemon::identity(&paths, true);
    let daemon = fake_daemon::serve(&paths, move |action| match action {
        ClientAction::Lifecycle(LifecycleCommand::Inspect) => {
            Ok(fake_daemon::lifecycle(identity.clone()))
        }
        ClientAction::Capacity(command) if **command == CapacityCommand::Status => Ok(
            ServerResult::Capacity(Box::new(status(Some(run(CapacityPhase::Pending, None))))),
        ),
        other => panic!("unexpected request {other:?}"),
    });
    let removed = SettingsTransaction(paths.clone())
        .apply(&snapshot.stamp, llama(None))
        .await;
    let Err(RemovalError::Busy(why)) = removed else {
        panic!("expected busy");
    };
    assert_eq!(
        why,
        "capacity probe run r1 is waiting for running work to finish"
    );
    let asked = daemon.await.unwrap();
    assert!(
        matches!(
            asked.as_slice(),
            [
                ClientAction::Lifecycle(LifecycleCommand::Inspect),
                ClientAction::Capacity(_)
            ]
        ),
        "{asked:?}"
    );
    let saved = SettingsStore::open(&paths.config).unwrap().load().unwrap();
    assert_eq!(context_pin(&saved.settings), Some(32_768));
}
