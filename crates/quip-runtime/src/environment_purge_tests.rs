use super::*;
use std::{
    ffi::OsString,
    os::unix::fs::{DirBuilderExt, symlink},
    path::PathBuf,
};

const HOUR: Duration = Duration::from_secs(3600);
const GRACE_MS: u64 = 3_600_000;

struct Fixture {
    _directory: tempfile::TempDir,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state");
        fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(state.join("environments"))
            .unwrap();
        Self {
            _directory: directory,
            state,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.state.join("environments").join(name)
    }

    /// A private file named `name`, last modified at `modified`.
    fn file(&self, name: &str, modified: SystemTime) -> PathBuf {
        let path = self.path(name);
        fs::write(&path, b"{}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        touch(&path, modified);
        path
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.state.join("environments"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

fn touch(path: &Path, modified: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

fn referenced(ids: &[EnvironmentId]) -> BTreeMap<EnvironmentId, EnvironmentReferences> {
    ids.iter()
        .map(|id| {
            (
                *id,
                EnvironmentReferences {
                    sessions: 1,
                    roots: 1,
                    archived_sessions: 0,
                },
            )
        })
        .collect()
}

#[test]
fn only_old_snapshots_no_chat_names_and_old_temporary_files_go() {
    let fixture = Fixture::new();
    let now = SystemTime::now();
    let old = now - 2 * HOUR;
    let recent = now - HOUR / 2;
    let named_old = EnvironmentId::new();
    let named_recent = EnvironmentId::new();
    let mut stale = vec![EnvironmentId::new(), EnvironmentId::new()];
    stale.sort();
    let unnamed_recent = EnvironmentId::new();
    let future = EnvironmentId::new();
    fixture.file(&format!("{named_old}.json"), old);
    fixture.file(&format!("{named_recent}.json"), recent);
    for id in &stale {
        fixture.file(&format!("{id}.json"), old);
    }
    fixture.file(&format!("{unnamed_recent}.json"), recent);
    fixture.file(&format!("{future}.json"), now + HOUR);
    fixture.file(&format!("{}.tmp", EnvironmentId::new()), old);
    fixture.file(&format!("{}.tmp", EnvironmentId::new()), recent);
    // Never deleted, whatever their age: other names, the ID spelled another
    // way, a link, a directory and a file others can read.
    fixture.file("notes.txt", old);
    fixture.file(&format!("{}.json.bak", EnvironmentId::new()), old);
    fixture.file(
        &format!("{}.json", EnvironmentId::new().to_string().to_uppercase()),
        old,
    );
    let target = fixture.file(&format!("{}.json", EnvironmentId::new()), recent);
    let link = fixture.path(&format!("{}.json", EnvironmentId::new()));
    symlink(&target, &link).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(fixture.path(&format!("{}.json", EnvironmentId::new())))
        .unwrap();
    let shared = fixture.file(&format!("{}.json", EnvironmentId::new()), old);
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o644)).unwrap();
    let references = referenced(&[named_old, named_recent, EnvironmentId::new()]);
    let before = fixture.names();

    let expected = |dry_run| PurgeReport {
        dry_run,
        deleted: stale.clone(),
        temporaries_removed: 1,
        kept_referenced: 2,
        // The recent snapshot, the link's target, the snapshot dated in the
        // future and the recent temporary file.
        kept_recent: 4,
        skipped: 6,
        failed: 0,
    };
    let report = purge(&fixture.state, &references, GRACE_MS, true, now).unwrap();
    assert_eq!(report, expected(true));
    assert_eq!(fixture.names(), before);

    let report = purge(&fixture.state, &references, GRACE_MS, false, now).unwrap();
    assert_eq!(report, expected(false));
    let gone: Vec<String> = before
        .iter()
        .filter(|name| !fixture.names().contains(name))
        .cloned()
        .collect();
    assert_eq!(gone.len(), 3);
    for id in &stale {
        assert!(gone.contains(&format!("{id}.json")));
    }
    assert!(gone.iter().any(|name| name.ends_with(".tmp")));
    assert!(target.exists() && fs::symlink_metadata(&link).is_ok());

    // Nothing more goes on a second run.
    let report = purge(&fixture.state, &references, GRACE_MS, false, now).unwrap();
    assert_eq!(
        report,
        PurgeReport {
            deleted: Vec::new(),
            temporaries_removed: 0,
            ..expected(false)
        }
    );
}

#[test]
fn a_file_touched_removed_or_replaced_after_the_listing_does_not_go() {
    let fixture = Fixture::new();
    let now = SystemTime::now();
    let old = now - 2 * HOUR;
    let mut ids: Vec<EnvironmentId> = (0..5).map(|_| EnvironmentId::new()).collect();
    ids.sort();
    let [touched, linked, opened, removed, stale] = ids[..] else {
        unreachable!()
    };
    for id in &ids {
        fixture.file(&format!("{id}.json"), old);
    }
    let temporary = fixture.file(&format!("{}.tmp", EnvironmentId::new()), old);
    let none = BTreeMap::new();
    let plan = plan(&fixture.state, &none, GRACE_MS, false, now).unwrap();
    assert_eq!(plan.stale.len(), 6);
    assert_eq!(plan.report, PurgeReport::default());

    // Between the listing and the deletions another process of this user
    // writes to one file, replaces one with a link to an old private file
    // and makes one readable by others, and removes two.
    touch(&fixture.path(&format!("{touched}.json")), now);
    let elsewhere = fixture.state.join("elsewhere.json");
    fs::write(&elsewhere, b"{}").unwrap();
    fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o600)).unwrap();
    touch(&elsewhere, old);
    let link = fixture.path(&format!("{linked}.json"));
    fs::remove_file(&link).unwrap();
    symlink(&elsewhere, &link).unwrap();
    fs::set_permissions(
        fixture.path(&format!("{opened}.json")),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    fs::remove_file(fixture.path(&format!("{removed}.json"))).unwrap();
    fs::remove_file(&temporary).unwrap();

    let report = apply(plan, &none, |path| fs::remove_file(path)).unwrap();
    assert_eq!(
        report,
        PurgeReport {
            deleted: vec![stale],
            kept_recent: 1,
            skipped: 2,
            ..PurgeReport::default()
        }
    );
    assert_eq!(
        fixture.names(),
        [touched, linked, opened].map(|id| format!("{id}.json"))
    );
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert!(elsewhere.exists());
}

#[test]
fn a_file_that_cannot_be_deleted_is_counted_and_the_others_still_go() {
    let fixture = Fixture::new();
    let now = SystemTime::now();
    let old = now - 2 * HOUR;
    let mut ids: Vec<EnvironmentId> = (0..3).map(|_| EnvironmentId::new()).collect();
    ids.sort();
    let [first, stuck, last] = ids[..] else {
        unreachable!()
    };
    for id in &ids {
        fixture.file(&format!("{id}.json"), old);
    }
    fixture.file(&format!("{}.tmp", EnvironmentId::new()), old);
    let stuck_path = fixture.path(&format!("{stuck}.json"));
    let none = BTreeMap::new();
    let listed = plan(&fixture.state, &none, GRACE_MS, false, now).unwrap();
    // As unlinking a file made immutable fails.
    let report = apply(listed, &none, |path| {
        if path == stuck_path {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        } else {
            fs::remove_file(path)
        }
    })
    .unwrap();
    assert_eq!(
        report,
        PurgeReport {
            deleted: vec![first, last],
            temporaries_removed: 1,
            failed: 1,
            ..PurgeReport::default()
        }
    );
    assert_eq!(fixture.names(), [format!("{stuck}.json")]);

    // A purge that cannot check any file again deletes none.
    if rustix::process::geteuid().is_root() {
        return;
    }
    fixture.file(&format!("{first}.json"), old);
    let directory = fixture.state.join("environments");
    let listed = plan(&fixture.state, &none, GRACE_MS, false, now).unwrap();
    assert_eq!(listed.stale.len(), 2);
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o600)).unwrap();
    let report = apply(listed, &none, |path| fs::remove_file(path));
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        report.unwrap(),
        PurgeReport {
            failed: 2,
            ..PurgeReport::default()
        }
    );
    assert_eq!(fixture.names().len(), 2);
}

#[test]
fn each_classification_reads_the_file_again() {
    let fixture = Fixture::new();
    let now = SystemTime::now();
    let id = EnvironmentId::new();
    let path = fixture.file(&format!("{id}.json"), now - 2 * HOUR);
    let name = OsString::from(format!("{id}.json"));
    let directory = fixture.state.join("environments");
    let cutoff = now.checked_sub(HOUR);
    let none = BTreeMap::new();
    assert_eq!(
        classify(&directory, &name, &none, cutoff).unwrap(),
        Entry::Stale(Stale::Snapshot(id))
    );
    // Named by a chat, touched or replaced by a link since it was read.
    assert_eq!(
        classify(&directory, &name, &referenced(&[id]), cutoff).unwrap(),
        Entry::Referenced
    );
    touch(&path, now);
    assert_eq!(
        classify(&directory, &name, &none, cutoff).unwrap(),
        Entry::Recent
    );
    fs::remove_file(&path).unwrap();
    assert_eq!(
        classify(&directory, &name, &none, cutoff).unwrap(),
        Entry::Gone
    );
    symlink("/etc/hosts", &path).unwrap();
    assert_eq!(
        classify(&directory, &name, &none, cutoff).unwrap(),
        Entry::Skipped
    );
}

#[test]
fn a_grace_period_older_than_the_clock_keeps_every_file() {
    let fixture = Fixture::new();
    let now = SystemTime::UNIX_EPOCH + HOUR;
    fixture.file(
        &format!("{}.json", EnvironmentId::new()),
        SystemTime::UNIX_EPOCH,
    );
    let report = purge(&fixture.state, &BTreeMap::new(), 2 * GRACE_MS, false, now).unwrap();
    assert_eq!(report.kept_recent, 1);
    assert!(report.deleted.is_empty());
}

#[test]
fn a_missing_store_has_nothing_to_purge_and_a_shared_one_is_refused() {
    let fixture = Fixture::new();
    let directory = fixture.state.join("environments");
    fs::remove_dir(&directory).unwrap();
    let report = purge(
        &fixture.state,
        &BTreeMap::new(),
        GRACE_MS,
        false,
        SystemTime::now(),
    )
    .unwrap();
    assert_eq!(report, PurgeReport::default());
    assert!(!directory.exists());

    fs::DirBuilder::new()
        .mode(0o755)
        .create(&directory)
        .unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    let stale = directory.join(format!("{}.json", EnvironmentId::new()));
    fs::write(&stale, b"{}").unwrap();
    fs::set_permissions(&stale, fs::Permissions::from_mode(0o600)).unwrap();
    touch(&stale, SystemTime::now() - 2 * HOUR);
    let error = purge(
        &fixture.state,
        &BTreeMap::new(),
        GRACE_MS,
        false,
        SystemTime::now(),
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "environment storage must be private and owned by this user"
    );
    assert!(stale.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn names_that_are_not_utf8_are_skipped() {
    use std::os::unix::ffi::OsStringExt;
    let fixture = Fixture::new();
    let name = OsString::from_vec(b"\xff.json".to_vec());
    let path = fixture.state.join("environments").join(&name);
    fs::write(&path, b"{}").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    touch(&path, SystemTime::now() - 2 * HOUR);
    let report = purge(
        &fixture.state,
        &BTreeMap::new(),
        GRACE_MS,
        false,
        SystemTime::now(),
    )
    .unwrap();
    assert_eq!(report.skipped, 1);
    assert!(path.exists());
}

#[test]
fn the_grace_period_has_a_floor_of_five_minutes() {
    assert!(grace_problem(MIN_PURGE_GRACE_MS - 1).is_some());
    assert_eq!(grace_problem(MIN_PURGE_GRACE_MS), None);
    assert_eq!(grace_problem(DEFAULT_PURGE_GRACE_MS), None);
}

#[test]
fn an_offline_purge_holds_the_state_lock_and_leaves_the_journal_as_it_was() {
    let fixture = Fixture::new();
    let root = fixture.state.parent().unwrap().to_owned();
    let paths = RuntimePaths::new(&fixture.state, root.join("config")).unwrap();
    // A state directory no daemon ever bound gets nothing created in it.
    let error = purge_offline(&paths, GRACE_MS, false).unwrap_err();
    assert_eq!(
        error.to_string(),
        "this state directory has no binding yet; start the daemon normally"
    );
    assert!(!fixture.state.join("daemon.lock").exists());
    assert!(!root.join("config").exists());

    // A daemon binds an empty state directory, and clients then add snapshots.
    fs::remove_dir(fixture.state.join("environments")).unwrap();
    let daemon = StateGuard::acquire(&paths).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(fixture.state.join("environments"))
        .unwrap();
    let old = SystemTime::now() - 2 * HOUR;
    let (named, stale) = (EnvironmentId::new(), EnvironmentId::new());
    fixture.file(&format!("{named}.json"), old);
    fixture.file(&format!("{stale}.json"), old);
    let database = daemon.paths.database();
    quip_store::Store::open(&database)
        .unwrap()
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: "/".into(),
                name: String::new(),
                environment: Some(named),
                tools: None,
            }),
            1,
        )
        .unwrap();
    let before = fixture.names();
    let error = purge_offline(&paths, GRACE_MS, false).unwrap_err();
    assert_eq!(error.to_string(), OFFLINE_BUSY);
    assert_eq!(fixture.names(), before);
    drop(daemon);

    let error = purge_offline(&paths, MIN_PURGE_GRACE_MS - 1, true).unwrap_err();
    assert_eq!(
        error.to_string(),
        "a purge keeps snapshots modified within the last 5 minutes at least"
    );
    let journal = fs::read(&database).unwrap();
    // SQLite's shared-memory and write-ahead files of a reader may remain.
    let files = |directory: &Path| {
        let mut names: Vec<_> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "journal.sqlite3-shm" && name != "journal.sqlite3-wal")
            .collect();
        names.sort();
        names
    };
    let state = files(&fixture.state);
    let report = purge_offline(&paths, GRACE_MS, false).unwrap();
    assert_eq!(
        report,
        PurgeReport {
            dry_run: false,
            deleted: vec![stale],
            kept_referenced: 1,
            ..PurgeReport::default()
        }
    );
    assert_eq!(fixture.names(), [format!("{named}.json")]);
    // The journal was only read: no schema step, backup or write.
    assert_eq!(fs::read(&database).unwrap(), journal);
    assert_eq!(files(&fixture.state), state);
    // The lock is released afterwards, and other directories are refused.
    drop(StateGuard::acquire(&paths).unwrap());
    let elsewhere = RuntimePaths::new(&fixture.state, root.join("other-config")).unwrap();
    assert!(matches!(
        purge_offline(&elsewhere, GRACE_MS, false),
        Err(RuntimeError::BindingMismatch(_))
    ));
}

#[tokio::test]
async fn an_offline_purge_without_the_journal_deletes_nothing() {
    let fixture = Fixture::new();
    let root = fixture.state.parent().unwrap().to_owned();
    let paths = RuntimePaths::new(&fixture.state, root.join("config")).unwrap();
    fs::remove_dir(fixture.state.join("environments")).unwrap();
    let daemon = StateGuard::acquire(&paths).unwrap();
    let database = daemon.paths.database();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(fixture.state.join("environments"))
        .unwrap();
    let old = SystemTime::now() - 2 * HOUR;
    let (named, stale) = (EnvironmentId::new(), EnvironmentId::new());
    fixture.file(&format!("{named}.json"), old);
    fixture.file(&format!("{stale}.json"), old);
    fixture.file(&format!("{}.tmp", EnvironmentId::new()), old);
    quip_store::Store::open(&database)
        .unwrap()
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: "/".into(),
                name: String::new(),
                environment: Some(named),
                tools: None,
            }),
            1,
        )
        .unwrap();
    drop(daemon);
    let before = fixture.names();

    // Moved aside, as before restoring a backup or to inspect it, the
    // journal cannot say which snapshots chats name, so nothing goes.
    let aside = root.join("journal-aside");
    fs::create_dir(&aside).unwrap();
    let journal_files = [
        "journal.sqlite3",
        "journal.sqlite3-wal",
        "journal.sqlite3-shm",
    ];
    for name in journal_files {
        let _ = fs::rename(fixture.state.join(name), aside.join(name));
    }
    for dry_run in [true, false] {
        let error = purge_offline(&paths, GRACE_MS, dry_run).unwrap_err();
        assert_eq!(error.to_string(), NO_JOURNAL);
        assert_eq!(fixture.names(), before);
    }
    // A new empty journal would make the next online purge consider
    // every snapshot unreferenced, even after another daemon restart.
    for _ in 0..2 {
        let error = crate::serve(paths.clone(), std::future::ready(()))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("restore journal.sqlite3"),
            "{error}"
        );
        assert!(!database.exists());
        assert_eq!(fixture.names(), before);
    }
    // Nor does an empty journal, as a partial restore leaves.
    fs::write(&database, b"").unwrap();
    let error = purge_offline(&paths, GRACE_MS, false).unwrap_err();
    assert_eq!(error.to_string(), NO_JOURNAL);
    assert_eq!(fixture.names(), before);
    let error = crate::serve(paths.clone(), std::future::ready(()))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("restore journal.sqlite3"),
        "{error}"
    );
    assert_eq!(fixture.names(), before);
    assert_eq!(fs::read(&database).unwrap(), b"");

    // With the journal back, the snapshot a chat names stays.
    fs::remove_file(&database).unwrap();
    for name in journal_files {
        let _ = fs::rename(aside.join(name), fixture.state.join(name));
    }
    let report = purge_offline(&paths, GRACE_MS, false).unwrap();
    assert_eq!(
        report,
        PurgeReport {
            deleted: vec![stale],
            temporaries_removed: 1,
            kept_referenced: 1,
            ..PurgeReport::default()
        }
    );
    assert_eq!(fixture.names(), [format!("{named}.json")]);
}

/// `count` new snapshot IDs in ascending order.
fn ordered(count: usize) -> Vec<EnvironmentId> {
    let mut ids: Vec<_> = (0..count).map(|_| EnvironmentId::new()).collect();
    ids.sort();
    ids
}

fn counts(sessions: u32, roots: u32, archived_sessions: u32) -> EnvironmentReferences {
    EnvironmentReferences {
        sessions,
        roots,
        archived_sessions,
    }
}

#[test]
fn a_listing_pages_snapshot_files_and_named_snapshots_whose_file_is_gone_by_id() {
    let fixture = Fixture::new();
    let ids = ordered(8);
    let at = |millis: u64| SystemTime::UNIX_EPOCH + Duration::from_millis(millis);
    // 0: a file two chats and a deleted one name; 1: named, file gone;
    // 2: a file nothing names; 3: only a deleted chat names it, file gone;
    // 4: named, but a file others can read; 5: a file dated in the future;
    // 6: named, but a link to a snapshot; 7: named, but a directory.
    let named = fixture.file(&format!("{}.json", ids[0]), at(1_700_000_000_123));
    let contents = br#"{"version":1,"variables":[]}"#;
    fs::write(&named, contents).unwrap();
    touch(&named, at(1_700_000_000_123));
    fixture.file(&format!("{}.json", ids[2]), at(1_700_000_100_000));
    let shared = fixture.file(&format!("{}.json", ids[4]), at(1_700_000_000_000));
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o644)).unwrap();
    let future = SystemTime::now() + 2 * HOUR;
    fixture.file(&format!("{}.json", ids[5]), future);
    symlink(&named, fixture.path(&format!("{}.json", ids[6]))).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(fixture.path(&format!("{}.json", ids[7])))
        .unwrap();
    // Never listed: temporary files, other names, and links, directories
    // and shared files that no chat names.
    fixture.file(&format!("{}.tmp", ids[1]), at(0));
    fixture.file("notes.txt", at(0));
    symlink(
        &named,
        fixture.path(&format!("{}.json", EnvironmentId::new())),
    )
    .unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(fixture.path(&format!("{}.json", EnvironmentId::new())))
        .unwrap();
    let unnamed_shared = fixture.file(&format!("{}.json", EnvironmentId::new()), at(0));
    fs::set_permissions(&unnamed_shared, fs::Permissions::from_mode(0o644)).unwrap();
    let references = BTreeMap::from([
        (ids[0], counts(2, 1, 1)),
        (ids[1], counts(1, 1, 0)),
        (ids[3], counts(0, 0, 1)),
        (ids[4], counts(1, 1, 0)),
        (ids[6], counts(1, 0, 0)),
        (ids[7], counts(2, 1, 0)),
    ]);
    let before = fixture.names();
    let summary =
        |id: EnvironmentId, bytes, modified_at, (sessions, roots, archived)| EnvironmentSummary {
            id,
            bytes,
            modified_at,
            sessions,
            root_sessions: roots,
            archived_sessions: archived,
        };
    let first = summary(ids[0], contents.len() as u64, 1_700_000_000_123, (2, 1, 1));
    let unnamed = summary(ids[2], 2, 1_700_000_100_000, (0, 0, 0));
    let future = summary(ids[5], 2, millis(future), (0, 0, 0));

    assert_eq!(
        list(&fixture.state, &references, None, 2).unwrap(),
        Listing {
            items: vec![first.clone()],
            next: Some(ids[1]),
            missing: vec![ids[1]],
            unreadable: Vec::new(),
        }
    );
    assert_eq!(
        list(&fixture.state, &references, Some(ids[1]), 2).unwrap(),
        Listing {
            items: vec![unnamed.clone()],
            next: Some(ids[4]),
            missing: Vec::new(),
            unreadable: vec![ids[4]],
        }
    );
    assert_eq!(
        list(&fixture.state, &references, Some(ids[4]), 2).unwrap(),
        Listing {
            items: vec![future.clone()],
            next: Some(ids[6]),
            missing: Vec::new(),
            unreadable: vec![ids[6]],
        }
    );
    // A page that ends exactly at the last snapshot has no next one.
    let whole = list(
        &fixture.state,
        &references,
        None,
        usize::from(MAX_ENVIRONMENT_PAGE),
    )
    .unwrap();
    assert_eq!(
        whole,
        Listing {
            items: vec![first, unnamed, future],
            next: None,
            missing: vec![ids[1]],
            unreadable: vec![ids[4], ids[6], ids[7]],
        }
    );
    assert_eq!(list(&fixture.state, &references, None, 7).unwrap(), whole);
    assert_eq!(
        list(&fixture.state, &references, Some(ids[6]), 1).unwrap(),
        Listing {
            unreadable: vec![ids[7]],
            ..Listing::default()
        }
    );
    // The cursor need not be a listed snapshot.
    assert_eq!(
        list(&fixture.state, &references, Some(ids[7]), 1).unwrap(),
        Listing::default()
    );
    // Listing reads metadata only and changes nothing.
    assert_eq!(fixture.names(), before);
    let chats = {
        let mut chats = [SessionId::new(), SessionId::new(), SessionId::new()];
        chats.sort();
        chats
    };
    let holder = |environment, session_id| SnapshotHolder {
        environment,
        session_id,
    };
    assert_eq!(
        Listing {
            missing: vec![ids[1]],
            unreadable: vec![ids[4], ids[6]],
            ..Listing::default()
        }
        .finish(vec![
            (ids[1], chats[2]),
            (ids[4], chats[0]),
            (ids[4], chats[1]),
            (ids[6], chats[0]),
        ]),
        EnvironmentPage {
            items: Vec::new(),
            next: None,
            missing: vec![holder(ids[1], chats[2])],
            unreadable: vec![
                holder(ids[4], chats[0]),
                holder(ids[4], chats[1]),
                holder(ids[6], chats[0]),
            ],
        }
    );
    assert_eq!(
        Listing {
            missing: vec![ids[6], ids[1]],
            unreadable: vec![ids[4]],
            ..Listing::default()
        }
        .unloadable(),
        [ids[1], ids[4], ids[6]]
    );
}

#[test]
fn a_page_examines_only_the_entries_of_its_snapshots_and_the_next_one() {
    let fixture = Fixture::new();
    let ids = ordered(200);
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    // A chat names the 103rd snapshot, whose file is gone.
    let gone = ids[102];
    for id in ids.iter().filter(|id| **id != gone) {
        fixture.file(&format!("{id}.json"), at);
    }
    let references = referenced(&[gone]);
    let mut examined = Vec::new();
    let mut stat = |path: &Path| {
        examined.push(path.file_name().unwrap().to_owned());
        fs::symlink_metadata(path)
    };
    let page = list_with(&fixture.state, &references, Some(ids[99]), 5, &mut stat).unwrap();
    assert_eq!(
        page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
        [ids[100], ids[101], ids[103], ids[104]]
    );
    assert_eq!(page.missing, [gone]);
    assert_eq!(page.next, Some(ids[104]));
    // The page's four files and the one after it; the missing snapshot has
    // no entry to examine.
    assert_eq!(
        examined,
        [100, 101, 103, 104, 105].map(|index| OsString::from(format!("{}.json", ids[index])))
    );

    // The whole directory at once examines each file once.
    examined.clear();
    let mut stat = |path: &Path| {
        examined.push(path.file_name().unwrap().to_owned());
        fs::symlink_metadata(path)
    };
    let whole = list_with(&fixture.state, &references, None, usize::MAX, &mut stat).unwrap();
    assert_eq!((whole.items.len(), whole.missing.len()), (199, 1));
    assert_eq!(whole.next, None);
    assert_eq!(examined.len(), 199);
}

#[test]
fn a_listing_of_a_missing_store_has_only_missing_snapshots_and_a_shared_one_is_refused() {
    let fixture = Fixture::new();
    let directory = fixture.state.join("environments");
    fs::remove_dir(&directory).unwrap();
    let named = EnvironmentId::new();
    let references = BTreeMap::from([(named, counts(1, 1, 0))]);
    assert_eq!(
        list(&fixture.state, &references, None, 10).unwrap(),
        Listing {
            missing: vec![named],
            ..Listing::default()
        }
    );
    assert!(!directory.exists());
    fs::DirBuilder::new()
        .mode(0o755)
        .create(&directory)
        .unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        list(&fixture.state, &references, None, 10)
            .unwrap_err()
            .to_string(),
        "environment storage must be private and owned by this user"
    );
}

#[test]
fn a_page_lists_between_one_and_five_hundred_snapshots() {
    assert!(page_problem(0).is_some());
    assert_eq!(page_problem(1), None);
    assert_eq!(page_problem(MAX_ENVIRONMENT_PAGE), None);
    assert!(page_problem(MAX_ENVIRONMENT_PAGE + 1).is_some());
}

#[test]
fn an_offline_listing_reads_the_journal_without_the_lock_and_changes_nothing() {
    let fixture = Fixture::new();
    let root = fixture.state.parent().unwrap().to_owned();
    let paths = RuntimePaths::new(&fixture.state, root.join("config")).unwrap();
    let error = list_offline(&paths, None, 10).unwrap_err();
    assert_eq!(error.to_string(), NO_BINDING);
    assert_eq!(survey_offline(&paths).unwrap_err().to_string(), NO_BINDING);
    assert!(!fixture.state.join("daemon.lock").exists());
    assert!(!root.join("config").exists());

    fs::remove_dir(fixture.state.join("environments")).unwrap();
    let daemon = StateGuard::acquire(&paths).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(fixture.state.join("environments"))
        .unwrap();
    let database = daemon.paths.database();
    // Bound, but with no journal yet: which snapshots chats name is unknown.
    assert_eq!(
        list_offline(&paths, None, 10).unwrap_err().to_string(),
        NO_JOURNAL_LIST
    );
    assert_eq!(
        survey_offline(&paths).unwrap_err().to_string(),
        NO_JOURNAL_LIST
    );
    let ids = ordered(2);
    let (kept, gone) = (ids[0], ids[1]);
    fixture.file(&format!("{kept}.json"), SystemTime::now());
    let mut store = quip_store::Store::open(&database).unwrap();
    let mut chats = Vec::new();
    for environment in [kept, gone, gone] {
        let CommandResult::Session(chat) = store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: SessionId::new(),
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: "/".into(),
                    name: String::new(),
                    environment: Some(environment),
                    tools: None,
                }),
                1,
            )
            .unwrap()
            .result
        else {
            panic!("expected a chat");
        };
        chats.push(chat.id);
    }
    drop(store);
    let journal = fs::read(&database).unwrap();
    let before = fixture.names();
    let mut missing: Vec<_> = chats[1..]
        .iter()
        .map(|session_id| SnapshotHolder {
            session_id: *session_id,
            environment: gone,
        })
        .collect();
    missing.sort();
    // The daemon still holds the state lock: a listing reads past it.
    let page = list_offline(&paths, None, 10).unwrap();
    // A survey reads every snapshot at once, as one page, and the root
    // chats that name each.
    let survey = survey_offline(&paths).unwrap();
    assert_eq!(survey.page, page);
    let mut gone_roots = chats[1..].to_vec();
    gone_roots.sort();
    assert_eq!(
        survey.roots,
        BTreeMap::from([(kept, vec![chats[0]]), (gone, gone_roots)])
    );
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, kept);
    assert_eq!(
        (page.items[0].sessions, page.items[0].root_sessions),
        (1, 1)
    );
    assert_eq!(page.missing, missing);
    assert_eq!(page.next, None);
    let first = list_offline(&paths, None, 1).unwrap();
    assert_eq!((first.items.len(), first.next), (1, Some(kept)));
    assert!(first.missing.is_empty());
    assert_eq!(
        list_offline(&paths, Some(kept), 1).unwrap().missing,
        missing
    );
    assert!(list_offline(&paths, None, 0).is_err());
    drop(daemon);
    assert_eq!(fs::read(&database).unwrap(), journal);
    assert_eq!(fixture.names(), before);
    let elsewhere = RuntimePaths::new(&fixture.state, root.join("other-config")).unwrap();
    assert!(matches!(
        list_offline(&elsewhere, None, 10),
        Err(RuntimeError::BindingMismatch(_))
    ));
    assert!(matches!(
        survey_offline(&elsewhere),
        Err(RuntimeError::BindingMismatch(_))
    ));
}
