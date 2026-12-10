//! `quip env purge` and `quip env list` through a journal-only daemon and
//! offline, with the snapshot files aged by hand.

use quip_types::*;
use std::{
    fs,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command as Process, Output, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};

/// macOS adds `__CF_USER_TEXT_ENCODING` to a process's environment when it
/// is missing, so it is set here on every platform.
const BASE: [(&str, &str); 4] = [
    ("HOME", "/nonexistent-home"),
    ("PATH", "/usr/bin:/bin"),
    ("SHELL", "/bin/sh"),
    ("__CF_USER_TEXT_ENCODING", "0x1F5:0x0:0x0"),
];

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("quip-env-purge-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["state", "work"] {
            fs::create_dir(root.path().join(name)).unwrap();
        }
        fs::set_permissions(root.path().join("state"), fs::Permissions::from_mode(0o700)).unwrap();
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        fs::canonicalize(self.root.path().join(name)).unwrap()
    }

    fn quip(&self, arguments: &[&str]) -> Output {
        self.quip_with(&[], arguments)
    }

    /// Run `quip` with `extra` added to its environment.
    fn quip_with(&self, extra: &[(&str, &str)], arguments: &[&str]) -> Output {
        Process::new(env!("CARGO_BIN_EXE_quip"))
            .env_clear()
            .envs(BASE)
            .envs(extra.iter().copied())
            .arg("--state-dir")
            .arg(self.path("state"))
            .arg("--config-dir")
            .arg(self.root.path().join("config"))
            .args(arguments)
            .current_dir(self.path("work"))
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn daemon(&self) -> Daemon {
        let mut daemon = Daemon(
            Process::new(env!("CARGO_BIN_EXE_quip"))
                .env_clear()
                .envs(BASE)
                .arg("--state-dir")
                .arg(self.path("state"))
                .arg("--config-dir")
                .arg(self.root.path().join("config"))
                .args(["daemon", "run"])
                .current_dir(self.path("work"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let socket = self.path("state").join("daemon.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&socket).is_err() {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "daemon exited before binding"
            );
            assert!(Instant::now() < deadline, "daemon socket did not appear");
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    fn snapshot(&self, id: EnvironmentId) -> PathBuf {
        self.path("state")
            .join("environments")
            .join(format!("{id}.json"))
    }

    /// A private file in the snapshot directory, as a client that captured
    /// an environment and never sent its command would leave.
    fn stray(&self) -> EnvironmentId {
        let id = EnvironmentId::new();
        fs::write(self.snapshot(id), b"{}").unwrap();
        fs::set_permissions(self.snapshot(id), fs::Permissions::from_mode(0o600)).unwrap();
        id
    }

    fn create(&self) -> Session {
        self.create_with(&[])
    }

    /// A chat whose snapshot also holds `extra`.
    fn create_with(&self, extra: &[(&str, &str)]) -> Session {
        let work = self.path("work");
        let output = self.quip_with(extra, &["session", "new", "--cwd", work.to_str().unwrap()]);
        match result(&output) {
            ServerResult::Command(outcome) => match outcome.result {
                CommandResult::Session(session) => session,
                other => panic!("expected a chat, got {other:?}"),
            },
            other => panic!("expected a receipt, got {other:?}"),
        }
    }
}

fn result(output: &Output) -> ServerResult {
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn report(output: &Output) -> PurgeReport {
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn refused(output: &Output, code: i32, message: &str) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8(output.stderr.clone()).unwrap();
    assert!(stderr.contains(message), "{stderr}");
}

fn age(path: &Path, by: Duration) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - by)
        .unwrap();
}

const TWO_HOURS: Duration = Duration::from_secs(2 * 3600);

#[test]
fn env_purge_deletes_unnamed_snapshots_through_the_daemon_and_offline() {
    let fixture = Fixture::new();
    let daemon = fixture.daemon();
    let chat = fixture.create();
    let deleted = fixture.create();
    let id = deleted.id.to_string();
    assert!(fixture.quip(&["session", "archive", &id]).status.success());
    // A refresh leaves the chat's previous snapshot named by no chat.
    let refreshed = fixture.create();
    let previous = refreshed.environment.unwrap();
    let output = fixture.quip(&["session", "refresh-env", &refreshed.id.to_string()]);
    let ServerResult::Command(outcome) = result(&output) else {
        panic!("expected a receipt: {output:?}");
    };
    let CommandResult::EnvironmentBound { session, .. } = outcome.result else {
        panic!("expected a binding");
    };
    let current = session.environment.unwrap();
    let named = [
        chat.environment.unwrap(),
        deleted.environment.unwrap(),
        current,
    ];
    let stray = fixture.stray();
    for id in named.iter().copied().chain([previous, stray]) {
        age(&fixture.snapshot(id), TWO_HOURS);
    }
    let mut stale = vec![previous, stray];
    stale.sort();

    // Too short a grace period is a usage error, before the daemon is asked.
    let output = fixture.quip(&["env", "purge", "--older-than", "4m"]);
    refused(&output, 2, "must be at least 5m");
    // A dry run changes nothing.
    let output = fixture.quip(&["env", "purge", "--dry-run"]);
    assert_eq!(
        report(&output),
        PurgeReport {
            dry_run: true,
            deleted: stale.clone(),
            kept_referenced: 3,
            ..PurgeReport::default()
        }
    );
    assert!(stale.iter().all(|id| fixture.snapshot(*id).exists()));
    // Two hours is not older than three.
    let output = fixture.quip(&["env", "purge", "--older-than", "3h"]);
    assert_eq!(
        report(&output),
        PurgeReport {
            kept_referenced: 3,
            kept_recent: 2,
            ..PurgeReport::default()
        }
    );
    let output = fixture.quip(&["env", "purge"]);
    assert_eq!(
        report(&output),
        PurgeReport {
            deleted: stale.clone(),
            kept_referenced: 3,
            ..PurgeReport::default()
        }
    );
    assert!(stale.iter().all(|id| !fixture.snapshot(*id).exists()));
    assert!(named.iter().all(|id| fixture.snapshot(*id).exists()));

    // Offline is refused while the daemon runs, and purges once it is gone,
    // here after it was killed with its journal's last writes in the log.
    let leftover = fixture.stray();
    age(&fixture.snapshot(leftover), TWO_HOURS);
    let output = fixture.quip(&["env", "purge", "--offline"]);
    refused(&output, 1, "purge without --offline");
    assert!(fixture.snapshot(leftover).exists());
    drop(daemon);
    let output = fixture.quip(&["env", "purge"]);
    refused(&output, 8, "run `quip env purge --offline`");
    let output = fixture.quip(&["env", "purge", "--offline", "--dry-run"]);
    assert_eq!(
        report(&output),
        PurgeReport {
            dry_run: true,
            deleted: vec![leftover],
            kept_referenced: 3,
            ..PurgeReport::default()
        }
    );
    let output = fixture.quip(&["env", "purge", "--offline"]);
    assert_eq!(report(&output).deleted, [leftover]);
    assert!(!fixture.snapshot(leftover).exists());
    assert!(named.iter().all(|id| fixture.snapshot(*id).exists()));

    // With the journal moved aside, which snapshots chats name is unknown,
    // so an offline purge deletes nothing.
    let aside = fixture.root.path().join("journal-aside");
    fs::create_dir(&aside).unwrap();
    let journal = [
        "journal.sqlite3",
        "journal.sqlite3-wal",
        "journal.sqlite3-shm",
    ];
    let state = fixture.path("state");
    for name in journal {
        let _ = fs::rename(state.join(name), aside.join(name));
    }
    let output = fixture.quip(&["env", "purge", "--offline"]);
    refused(&output, 1, "restore journal.sqlite3 before purging");
    assert!(named.iter().all(|id| fixture.snapshot(*id).exists()));
    for name in journal {
        let _ = fs::rename(aside.join(name), state.join(name));
    }

    // The daemon starts again on the journal the offline purge read.
    let _daemon = fixture.daemon();
    let output = fixture.quip(&["session", "show", &chat.id.to_string()]);
    assert!(matches!(result(&output), ServerResult::Session(_)));
}

/// A file that cannot be deleted is counted while the others go, and the
/// command prints its report and then exits 1.
#[cfg(target_os = "macos")]
#[test]
fn env_purge_reports_a_file_it_cannot_delete_and_exits_1() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    fixture.create();
    let mut strays = [fixture.stray(), fixture.stray()];
    strays.sort();
    for id in strays {
        age(&fixture.snapshot(id), TWO_HOURS);
    }
    let flags = |flag: &str| {
        let status = Process::new("/usr/bin/chflags")
            .arg(flag)
            .arg(fixture.snapshot(strays[0]))
            .status()
            .unwrap();
        assert!(status.success());
    };
    flags("uchg");
    let output = fixture.quip(&["env", "purge"]);
    flags("nouchg");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: PurgeReport = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report,
        PurgeReport {
            deleted: vec![strays[1]],
            kept_referenced: 1,
            failed: 1,
            ..PurgeReport::default()
        }
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("1 file in ") && stderr.contains("could not be deleted and was kept"),
        "{stderr}"
    );
    assert!(fixture.snapshot(strays[0]).exists());
    assert!(!fixture.snapshot(strays[1]).exists());
}

fn page(output: &Output) -> EnvironmentPage {
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn env_list_pages_snapshots_and_names_chats_whose_snapshot_is_gone_without_their_values() {
    let fixture = Fixture::new();
    let daemon = fixture.daemon();
    let marker = format!(
        "quip-list-marker-{}",
        SessionId::new().to_string().replace('-', "")
    );
    let name = format!("QUIP_LIST_{}", marker.replace('-', "_").to_uppercase());
    let chat = fixture.create_with(&[("QUIP_PRIVACY_MARKER", &marker), (&name, "named")]);
    let gone = fixture.create();
    fs::remove_file(fixture.snapshot(gone.environment.unwrap())).unwrap();
    // A snapshot others can read, as a restore with the wrong mode leaves
    // it: the chat cannot load it, so it is listed with the chat to refresh.
    let shared = fixture.create();
    fs::set_permissions(
        fixture.snapshot(shared.environment.unwrap()),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let deleted = fixture.create();
    let id = deleted.id.to_string();
    assert!(fixture.quip(&["session", "archive", &id]).status.success());
    let stray = fixture.stray();
    let mut files = vec![
        chat.environment.unwrap(),
        deleted.environment.unwrap(),
        stray,
    ];
    files.sort();
    let missing = vec![SnapshotHolder {
        environment: gone.environment.unwrap(),
        session_id: gone.id,
    }];
    let unreadable = vec![SnapshotHolder {
        environment: shared.environment.unwrap(),
        session_id: shared.id,
    }];
    let private = |output: &Output| {
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        assert!(!text.contains(&marker), "{text}");
        assert!(!text.contains(&name.to_lowercase()) && !text.contains(&name));
    };

    let output = fixture.quip(&["env", "list"]);
    private(&output);
    let whole = page(&output);
    assert_eq!(whole.next, None);
    assert_eq!(whole.missing, missing);
    assert_eq!(whole.unreadable, unreadable);
    assert_eq!(
        whole.items.iter().map(|item| item.id).collect::<Vec<_>>(),
        files
    );
    let item = |id: EnvironmentId| whole.items.iter().find(|item| item.id == id).unwrap();
    let named = item(chat.environment.unwrap());
    assert_eq!(
        (named.sessions, named.root_sessions, named.archived_sessions),
        (1, 1, 0)
    );
    assert_eq!(
        named.bytes,
        fs::metadata(fixture.snapshot(chat.environment.unwrap()))
            .unwrap()
            .len()
    );
    assert_eq!(item(deleted.environment.unwrap()).archived_sessions, 1);
    assert_eq!(item(stray).sessions, 0);

    // Pages of one snapshot: a file, then the next after it.
    let mut paged = Vec::new();
    let mut gaps = Vec::new();
    let mut unusable = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let mut arguments = vec!["env", "list", "--limit", "1"];
        if let Some(after) = &after {
            arguments.extend(["--after", after]);
        }
        let output = fixture.quip(&arguments);
        private(&output);
        let page = page(&output);
        assert_eq!(
            page.items.len() + page.missing.len() + page.unreadable.len(),
            1
        );
        paged.extend(page.items.into_iter().map(|item| item.id));
        gaps.extend(page.missing);
        unusable.extend(page.unreadable);
        match page.next {
            Some(next) => after = Some(next.to_string()),
            None => break,
        }
    }
    assert_eq!(paged, files);
    assert_eq!(gaps, missing);
    assert_eq!(unusable, unreadable);
    for limit in ["0", "501"] {
        let output = fixture.quip(&["env", "list", "--limit", limit]);
        refused(&output, 2, "--limit");
    }

    // Offline reads the same, with the daemon running or gone.
    let output = fixture.quip(&["env", "list", "--offline"]);
    private(&output);
    assert_eq!(page(&output), whole);
    drop(daemon);
    let output = fixture.quip(&["env", "list"]);
    refused(&output, 8, "run `quip env list --offline`");
    let output = fixture.quip(&["env", "list", "--offline"]);
    assert_eq!(page(&output), whole);

    // Without the journal, which chats name a snapshot is unknown.
    let state = fixture.path("state");
    let aside = fixture.root.path().join("journal-aside");
    fs::create_dir(&aside).unwrap();
    let journal = [
        "journal.sqlite3",
        "journal.sqlite3-wal",
        "journal.sqlite3-shm",
    ];
    for name in journal {
        let _ = fs::rename(state.join(name), aside.join(name));
    }
    let output = fixture.quip(&["env", "list", "--offline"]);
    refused(&output, 1, "restore journal.sqlite3 before listing them");
    for name in journal {
        let _ = fs::rename(aside.join(name), state.join(name));
    }
}
