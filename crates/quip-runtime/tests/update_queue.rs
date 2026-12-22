#![cfg(feature = "server")]

use quip_runtime::{
    RuntimePaths, SettingsError,
    service::ServiceError,
    update_queue::{UpdateQueue, UpdateQueueError},
};
use std::{
    fs::{self, DirBuilder},
    os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    time::Duration,
};

const FIRST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SECOND: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[test]
fn the_build_notice_tracks_the_builder_without_blocking_discovery() {
    use quip_runtime::daemon_state::building_update;
    let f = Fixture::new();
    let queue = f.queue();
    assert!(!building_update(&f.paths));
    let notice = queue.announce_build().unwrap();
    assert!(building_update(&f.paths));
    assert!(queue.begin_source_check(true, 42).unwrap().is_some());
    assert!(!queue.has_pending().unwrap());
    drop(notice);
    assert!(!building_update(&f.paths));
}

struct Fixture {
    _root: tempfile::TempDir,
    paths: RuntimePaths,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        for path in [&paths.state, &paths.config] {
            DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        Self { _root: root, paths }
    }

    fn queue(&self) -> UpdateQueue {
        UpdateQueue::open(&self.paths).unwrap().unwrap()
    }

    fn staged(&self, digest: &str) -> PathBuf {
        self.paths
            .config
            .canonicalize()
            .unwrap()
            .join("service/bin")
            .join(digest)
            .join("strapon")
    }

    fn record(&self) -> PathBuf {
        self.paths.config.join("pending-update.json")
    }
}

#[test]
fn queued_update_retains_its_install_path_across_retries() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let directory = fixture.paths.state.parent().unwrap();
    let cargo = directory.join(".cargo/bin/quip");
    let other = directory.join("bin/quip");
    let initial = queue
        .stage_for_install(None, FIRST, Some(&cargo), |digest| {
            Ok(fixture.staged(digest))
        })
        .unwrap();
    assert!(matches!(
        queue.stage_for_install(None, FIRST, Some(&other), |_| panic!("stale install path")),
        Err(UpdateQueueError::Stale)
    ));
    let reopened = fixture.queue();
    let retry = reopened
        .stage_for_install(None, FIRST, Some(&cargo), |digest| {
            Ok(fixture.staged(digest))
        })
        .unwrap();
    assert_eq!(retry, initial);
    let claim = reopened
        .claim(|digest| Ok(fixture.staged(digest)))
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.candidate().install_path.as_deref(),
        Some(cargo.as_path())
    );
    claim.complete().unwrap();
    let completed: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.record()).unwrap()).unwrap();
    assert_eq!(completed["version"], 1);
    assert!(completed["latest"].get("install_path").is_none());
}

#[test]
fn opens_legacy_pending_approvals_without_a_destination() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let expected = queue
        .stage(None, FIRST, |digest| Ok(fixture.staged(digest)))
        .unwrap();
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.record()).unwrap()).unwrap();
    record["version"] = 1.into();
    assert!(record["latest"].get("install_path").is_none());
    fs::write(fixture.record(), serde_json::to_vec(&record).unwrap()).unwrap();
    let claim = queue
        .claim(|digest| Ok(fixture.staged(digest)))
        .unwrap()
        .unwrap();
    assert_eq!(claim.candidate(), &expected);
}

#[test]
fn queue_accepts_the_quip_executable_at_the_approved_digest() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    assert!(matches!(
        queue.stage(None, FIRST, |digest| Ok(fixture
            .staged(digest)
            .with_file_name("quip-other"))),
        Err(UpdateQueueError::Invalid(_))
    ));
    let candidate = queue
        .stage(None, FIRST, |digest| {
            Ok(fixture.staged(digest).with_file_name("quip"))
        })
        .unwrap();
    let claim = queue
        .claim(|digest| Ok(fixture.staged(digest).with_file_name("quip")))
        .unwrap()
        .unwrap();
    assert_eq!(claim.candidate(), &candidate);
    claim.complete().unwrap();
}

#[test]
fn active_claim_blocks_supersession_and_remains_pending_after_a_retryable_failure() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let initial = queue
        .stage(None, FIRST, |digest| Ok(fixture.staged(digest)))
        .unwrap();
    let claim = queue
        .claim(|digest| Ok(fixture.staged(digest)))
        .unwrap()
        .unwrap();
    assert_eq!(claim.candidate(), &initial);

    let competing_queue = fixture.queue();
    assert!(matches!(
        competing_queue.stage(Some(initial.id), SECOND, |_| panic!(
            "must not stage under another claim"
        )),
        Err(UpdateQueueError::Busy)
    ));
    assert!(matches!(
        competing_queue.claim(|_| panic!("must not verify under another claim")),
        Err(UpdateQueueError::Busy)
    ));

    drop(claim);
    let queue = fixture.queue();
    let claim = queue
        .claim(|digest| Ok(fixture.staged(digest)))
        .unwrap()
        .unwrap();
    assert_eq!(claim.candidate(), &initial);
    claim.complete().unwrap();
    assert!(
        fixture
            .queue()
            .claim(|_| panic!("empty queue"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn only_a_verified_stage_can_replace_the_pending_candidate() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let initial = queue
        .stage(None, FIRST, |digest| Ok(fixture.staged(digest)))
        .unwrap();
    assert_eq!(
        queue
            .stage(None, FIRST, |digest| Ok(fixture.staged(digest)))
            .unwrap(),
        initial
    );
    assert!(matches!(
        queue.stage(Some(initial.id), SECOND, |_| Err(ServiceError::Ownership(
            "digest did not match".into()
        ))),
        Err(UpdateQueueError::Service(ServiceError::Ownership(_)))
    ));
    assert!(matches!(
        queue.stage(Some(initial.id), SECOND, |_| Ok(fixture.staged(FIRST))),
        Err(UpdateQueueError::Invalid(_))
    ));
    let claim = fixture.queue();
    assert_eq!(
        claim
            .claim(|digest| Ok(fixture.staged(digest)))
            .unwrap()
            .unwrap()
            .candidate(),
        &initial
    );

    let replacement = queue
        .stage(
            Some(initial.id),
            SECOND,
            |digest| Ok(fixture.staged(digest)),
        )
        .unwrap();
    let reopened = fixture.queue();
    let claim = reopened
        .claim(|digest| Ok(fixture.staged(digest)))
        .unwrap()
        .unwrap();
    assert_eq!(claim.candidate(), &replacement);
    assert_ne!(claim.candidate().id, initial.id);
}

#[test]
fn invalid_checksums_and_modified_staged_bytes_do_not_get_an_activation_claim() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    assert!(matches!(
        queue.stage(None, "not-a-sha256", |_| panic!(
            "invalid digest must fail before staging"
        )),
        Err(UpdateQueueError::Invalid(_))
    ));
    let expected = queue
        .stage(None, FIRST, |digest| Ok(fixture.staged(digest)))
        .unwrap();
    assert!(matches!(
        queue.claim(|_| Err(ServiceError::Ownership(
            "candidate no longer matches its digest".into()
        ))),
        Err(UpdateQueueError::Service(ServiceError::Ownership(_)))
    ));
    assert_eq!(
        queue
            .claim(|digest| Ok(fixture.staged(digest)))
            .unwrap()
            .unwrap()
            .candidate(),
        &expected
    );
}

#[test]
fn retrying_old_approval_cannot_replace_or_requeue_a_newer_candidate() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let original_stamp = queue.stamp().unwrap();
    assert!(original_stamp.is_none());
    let first = queue
        .stage(original_stamp, FIRST, |digest| Ok(fixture.staged(digest)))
        .unwrap();
    let second_stamp = queue.stamp().unwrap();
    assert_eq!(second_stamp, Some(first.id));
    let second = queue
        .stage(second_stamp, SECOND, |digest| Ok(fixture.staged(digest)))
        .unwrap();
    assert!(matches!(
        queue.stage(original_stamp, FIRST, |_| panic!(
            "stale approval must not stage"
        )),
        Err(UpdateQueueError::Stale)
    ));
    queue
        .claim(|digest| Ok(fixture.staged(digest)))
        .unwrap()
        .unwrap()
        .complete()
        .unwrap();
    let reopened = fixture.queue();
    assert_eq!(reopened.stamp().unwrap(), Some(second.id));
    assert!(matches!(
        reopened.stage(original_stamp, FIRST, |_| panic!(
            "stale approval must not stage"
        )),
        Err(UpdateQueueError::Stale)
    ));
    assert_eq!(
        reopened
            .stage(second_stamp, SECOND, |digest| Ok(fixture.staged(digest)))
            .unwrap(),
        second
    );
    assert!(
        reopened
            .claim(|_| panic!("replay must not requeue"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_stale_claim_cannot_clear_a_changed_record() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    queue
        .stage(None, FIRST, |digest| Ok(fixture.staged(digest)))
        .unwrap();
    let claim = queue
        .claim(|digest| Ok(fixture.staged(digest)))
        .unwrap()
        .unwrap();
    let replacement = fs::read_to_string(fixture.record())
        .unwrap()
        .replace(FIRST, SECOND);
    fs::write(fixture.record(), &replacement).unwrap();
    assert!(matches!(
        claim.complete(),
        Err(UpdateQueueError::Storage(SettingsError::Conflict))
    ));
    assert_eq!(fs::read_to_string(fixture.record()).unwrap(), replacement);
}

#[test]
fn queue_reads_are_private_and_bound_to_the_canonical_state_and_config() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    assert!(queue.claim(|_| panic!("empty queue")).unwrap().is_none());
    assert_eq!(fs::read_dir(&fixture.paths.config).unwrap().count(), 0);

    let queued = queue
        .stage(None, FIRST, |digest| Ok(fixture.staged(digest)))
        .unwrap();
    assert_eq!(
        fs::metadata(fixture.record()).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let alias = fixture.paths.config.with_file_name("config-alias");
    symlink(&fixture.paths.config, &alias).unwrap();
    let paths = RuntimePaths {
        remote: false,
        launch: Default::default(),
        state: fixture.paths.state.clone(),
        config: alias,
    };
    let alias_queue = UpdateQueue::open(&paths).unwrap().unwrap();
    assert_eq!(
        alias_queue
            .claim(|digest| Ok(fixture.staged(digest)))
            .unwrap()
            .unwrap()
            .candidate(),
        &queued
    );

    let state = fixture.paths.state.with_file_name("another-state");
    fs::create_dir(&state).unwrap();
    let other_queue = UpdateQueue::open(&RuntimePaths::new(state, &fixture.paths.config).unwrap())
        .unwrap()
        .unwrap();
    assert!(matches!(
        other_queue.claim(|_| panic!("wrong installation must not activate")),
        Err(UpdateQueueError::Invalid(_))
    ));
    let record = fixture.record();
    let renamed = record.with_file_name("actual-pending-update.json");
    fs::rename(&record, &renamed).unwrap();
    symlink(Path::new("actual-pending-update.json"), record).unwrap();
    assert!(matches!(
        queue.claim(|_| panic!("symlink must not be read")),
        Err(UpdateQueueError::Storage(_))
    ));
}

#[test]
fn automatic_source_checks_share_the_interval_and_prioritize_queued_work() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let now = 100_000;
    assert!(queue.source_check_due(now).unwrap());
    let check = queue.begin_source_check(true, now).unwrap().unwrap();
    assert!(matches!(
        fixture.queue().begin_source_check(true, now),
        Err(UpdateQueueError::Busy)
    ));
    drop(check);
    assert!(!fixture.queue().source_check_due(now + 1).unwrap());
    assert!(queue.begin_source_check(true, now + 1).unwrap().is_none());
    assert!(queue.begin_source_check(false, now + 1).unwrap().is_some());
    assert!(queue.source_check_due(now).unwrap());
    let last = now + 1;
    assert_eq!(
        fixture.queue().next_source_check(last).unwrap(),
        Duration::from_secs(300)
    );
    assert_eq!(
        queue.next_source_check(last + 299_950).unwrap(),
        Duration::from_millis(50)
    );
    assert!(!queue.source_check_due(last + 299_999).unwrap());
    assert!(queue.source_check_due(last + 300_000).unwrap());
    assert!(
        queue
            .begin_source_check(true, last + 300_000)
            .unwrap()
            .is_some()
    );
    assert!(!fixture.queue().source_check_due(last + 300_001).unwrap());
    queue
        .stage(None, FIRST, |digest| Ok(fixture.staged(digest)))
        .unwrap();
    assert!(
        queue
            .begin_source_check(true, last + 300_001)
            .unwrap()
            .is_some()
    );
}

#[test]
fn an_automatic_waiter_can_refresh_its_own_build_and_keep_it_on_failure() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let path = fixture.paths.state.with_file_name("quip");
    let stage = |digest: &str| Ok(fixture.staged(digest));
    let mut check = queue.begin_source_check(true, 0).unwrap().unwrap();
    assert!(!check.refresh_due(300_000).unwrap());
    let first = check.stage_automatic(None, FIRST, &path, stage).unwrap();
    assert_eq!(
        queue.pending_approval().unwrap(),
        Some((first.id, FIRST.into()))
    );
    {
        let _claim = queue.claim(stage).unwrap().unwrap();
        assert!(!check.refresh_due(299_999).unwrap());
        assert!(matches!(
            check.refresh_due(300_000),
            Err(UpdateQueueError::Busy)
        ));
    }
    assert!(check.refresh_due(300_000).unwrap());
    assert_eq!(
        queue.next_source_check(300_001).unwrap(),
        Duration::from_millis(299_999)
    );
    let stamp = Some(first.id);
    assert!(matches!(
        check.stage_automatic(stamp, SECOND, &path.with_file_name("other"), |_| panic!()),
        Err(UpdateQueueError::Stale)
    ));
    assert!(matches!(
        check.stage_automatic(stamp, SECOND, &path, |_| Err(ServiceError::Ownership(
            "bad build".into()
        ))),
        Err(UpdateQueueError::Service(ServiceError::Ownership(_)))
    ));
    assert_eq!(queue.claim(stage).unwrap().unwrap().candidate(), &first);
    assert!(!check.refresh_due(599_999).unwrap());
    assert!(check.refresh_due(600_000).unwrap());
    let next = check.stage_automatic(stamp, SECOND, &path, stage).unwrap();
    assert_ne!(next.id, first.id);
    assert_eq!(
        queue.pending_approval().unwrap(),
        Some((next.id, SECOND.into()))
    );
    assert_eq!(queue.claim(stage).unwrap().unwrap().candidate(), &next);
    assert!(check.refresh_due(900_000).unwrap());
}

#[test]
fn an_explicit_selection_during_a_refresh_wins_even_for_the_same_build() {
    for digest in [FIRST, SECOND] {
        let fixture = Fixture::new();
        let queue = fixture.queue();
        let path = fixture.paths.state.with_file_name("quip");
        let stage = |digest: &str| Ok(fixture.staged(digest));
        let mut check = queue.begin_source_check(true, 0).unwrap().unwrap();
        let automatic = check.stage_automatic(None, FIRST, &path, stage).unwrap();
        assert!(check.refresh_due(300_000).unwrap());
        let selected = fixture
            .queue()
            .stage_explicit(Some(automatic.id), digest, &path, stage)
            .unwrap();
        assert_ne!(automatic.id, selected.id);
        for stamp in [automatic.id, selected.id] {
            assert!(matches!(
                check.stage_automatic(Some(stamp), digest, &path, |_| panic!("manual approval")),
                Err(UpdateQueueError::Stale)
            ));
        }
        assert!(!check.refresh_due(600_000).unwrap());
        assert!(queue.source_check_due(600_000).unwrap());
        assert_eq!(queue.claim(stage).unwrap().unwrap().candidate(), &selected);
    }
}

#[test]
fn activation_during_a_build_cannot_reopen_the_completed_approval() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let path = fixture.paths.state.with_file_name("quip");
    let stage = |digest: &str| Ok(fixture.staged(digest));
    let mut check = queue.begin_source_check(true, 0).unwrap().unwrap();
    let first = check.stage_automatic(None, FIRST, &path, stage).unwrap();
    assert!(check.refresh_due(300_000).unwrap());
    let claim = queue.claim(stage).unwrap().unwrap();
    assert!(matches!(
        check.stage_automatic(Some(first.id), SECOND, &path, |_| panic!(
            "activation in progress"
        )),
        Err(UpdateQueueError::Busy)
    ));
    claim.complete().unwrap();
    assert_eq!(queue.stamp().unwrap(), Some(first.id));
    assert!(matches!(
        check.stage_automatic(Some(first.id), SECOND, &path, |_| panic!(
            "already installed"
        )),
        Err(UpdateQueueError::Stale)
    ));
    assert!(!check.refresh_due(600_000).unwrap());
    assert!(!queue.has_pending().unwrap());
}

#[test]
fn a_source_check_cannot_adopt_another_waiters_approval() {
    let fixture = Fixture::new();
    let queue = fixture.queue();
    let path = fixture.paths.state.with_file_name("quip");
    let stage = |digest: &str| Ok(fixture.staged(digest));
    let mut check = queue.begin_source_check(true, 0).unwrap().unwrap();
    let selected = queue.stage_explicit(None, FIRST, &path, stage).unwrap();
    for stamp in [None, Some(selected.id)] {
        assert!(matches!(
            check.stage_automatic(stamp, FIRST, &path, |_| panic!(
                "cannot claim existing approval"
            )),
            Err(UpdateQueueError::Stale)
        ));
    }
    drop(check);
    let mut resumed = queue.begin_source_check(true, 300_000).unwrap().unwrap();
    assert!(!resumed.refresh_due(300_000).unwrap());
    assert!(matches!(
        resumed.stage_automatic(Some(selected.id), SECOND, &path, |_| panic!(
            "earlier approval"
        )),
        Err(UpdateQueueError::Stale)
    ));
    assert_eq!(queue.claim(stage).unwrap().unwrap().candidate(), &selected);
}
